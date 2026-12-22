import assert from 'node:assert/strict';
import { once } from 'node:events';
import { createServer, request } from 'node:http';
import { createConnection } from 'node:net';
import test from 'node:test';
import { isPublicAddress, startServiceProxy } from './proxy.mjs';

const serviceId = 'svc_00000000-0000-4000-8000-000000000001';
const url = 'http://localhost:4321';
const navigation = { 'sec-fetch-site': 'none', 'sec-fetch-mode': 'navigate', 'sec-fetch-dest': 'document' };
const auth = proxy => 'Basic ' + Buffer.from(`${proxy.username}:${proxy.password}`).toString('base64');
function send(proxy, path, headers = {}) {
  return new Promise((resolve, reject) => {
    request(proxy.origin, { path, headers, agent: false }, async res => {
      try {
        const chunks = [];
        for await (const chunk of res) chunks.push(chunk);
        resolve([res.statusCode, Buffer.concat(chunks).toString(), res.headers.location]);
      } catch (error) { reject(error); }
    }).on('error', reject).end();
  });
}
function raw(proxy, text) {
  const socket = createConnection(Number(new URL(proxy.origin).port), '127.0.0.1', () => socket.write(text));
  socket.on('error', () => {});
  return socket;
}

test('authenticated proxy relays HTTP/WS, rejects foreign initiators and unverified CONNECT, revokes streams', { timeout: 10_000 }, async t => {
  const calls = [];
  const server = createServer((req, res) => {
    assert.equal(req.headers['proxy-authorization'], undefined);
    if (req.url === '/redirect') res.writeHead(302, { location: 'http://rebind.invalid/' });
    res.end(`remote${req.url}`);
  });
  server.on('upgrade', (req, socket) => {
    assert.equal(req.headers['proxy-authorization'], undefined);
    socket.write('HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n');
    socket.pipe(socket);
  });
  server.listen(0, '127.0.0.1');
  t.after(() => server.close());
  await once(server, 'listening');
  let services = [{ serviceId, port: 4321, protocol: 'tcp' }];
  const proxy = await startServiceProxy({ url, resolve: async () => [
    { address: '93.184.216.34', family: 4 }, { address: '127.0.0.1', family: 4 },
  ], sdk: {
    list: () => services,
    connect: async args => {
      calls.push(args);
      return createConnection(server.address().port, '127.0.0.1');
    },
  } });
  t.after(() => proxy.close());
  const bootstrap = { ...navigation, 'proxy-authorization': auth(proxy) };
  const headers = { ...bootstrap, 'sec-fetch-site': 'same-origin' };
  assert.equal((await send(proxy, url, navigation))[0], 407);
  assert.equal((await send(proxy, url, { ...headers, origin: 'https://foreign.invalid' }))[0], 403);
  assert.equal((await send(proxy, url, { ...headers, 'sec-fetch-site': 'cross-site' }))[0], 403);
  assert.equal((await send(proxy, url, { 'proxy-authorization': auth(proxy) }))[0], 403);
  for (const denied of ['http://localhost.:4321/', 'http://127.1:4321/', 'http://localhost:4322/', 'http://[::ffff:c000:203]/']) {
    assert.equal((await send(proxy, denied, headers))[0], 403);
  }
  const connect = raw(proxy, `CONNECT localhost:4321 HTTP/1.1\r\nHost: localhost:4321\r\nProxy-Authorization: ${auth(proxy)}\r\n\r\n`);
  assert.match((await once(connect, 'data'))[0].toString(), /^HTTP\/1.1 200/);
  const tlsClosed = once(connect, 'close');
  connect.write(Buffer.from([0x16, 0x03, 0x01, 0x00, 0x01, 0x00]));
  await tlsClosed;
  assert.equal((await send(proxy, url, { ...bootstrap, referer: 'https://foreign.invalid/' }))[0], 403);
  assert.deepEqual(calls, []);
  assert.deepEqual(await send(proxy, url, bootstrap), [200, 'remote/', undefined]);
  assert.deepEqual(await send(proxy, url, bootstrap), [200, 'remote/', undefined]);
  assert.deepEqual(await send(proxy, url + '/app?q=1', headers), [200, 'remote/app?q=1', undefined]);
  const redirect = await send(proxy, url + '/redirect', headers);
  assert.equal(redirect[0], 302);
  assert.equal((await send(proxy, redirect[2], headers))[0], 403);
  const ws = origin => raw(proxy, `GET ws://localhost:4321/hmr HTTP/1.1\r\nHost: localhost:4321\r\nOrigin: ${origin}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nProxy-Authorization: ${auth(proxy)}\r\n\r\n`);
  assert.match((await once(ws('https://foreign.invalid'), 'data'))[0].toString(), /^HTTP\/1.1 403/);
  const socket = ws(url);
  assert.match((await once(socket, 'data'))[0].toString(), /^HTTP\/1.1 101/);
  socket.write('hmr');
  assert.equal((await once(socket, 'data'))[0].toString(), 'hmr');
  assert.deepEqual(calls, Array.from({ length: 5 }, () => ({ serviceId })));
  const waiting = raw(proxy, `CONNECT localhost:4321 HTTP/1.1\r\nHost: localhost:4321\r\nProxy-Authorization: ${auth(proxy)}\r\n\r\n`);
  assert.match((await once(waiting, 'data'))[0].toString(), /^HTTP\/1.1 200/);
  const stopped = Promise.all([once(socket, 'close'), once(waiting, 'close')]);
  proxy.revoke(serviceId);
  await stopped;
  assert.equal((await send(proxy, url, headers))[0], 403);
  services = [{ ...services[0], serviceId: serviceId.replace(/1$/, '2') }];
  assert.equal((await send(proxy, url, headers))[0], 403);
  assert.equal(calls.length, 5);
});

test('only public unicast IPs are eligible for client-side dial', () => {
  for (const ip of ['93.184.216.34', '2606:4700::1']) assert.equal(isPublicAddress(ip), true, ip);
  for (const ip of ['0.1.2.3', '10.1.2.3', '127.0.0.1', '100.127.255.255', '169.254.169.254', '172.31.255.255',
    '192.168.0.1', '192.0.0.9', '192.0.2.1', '198.19.0.1', '198.51.100.1', '203.0.113.1', '239.0.0.1',
    '255.255.255.255', '::1', '::ffff:93.184.216.34', 'fc00::1', 'fe80::1', '64:ff9b::7f00:1', '2002:7f00:1::',
    '2001:db8::1', '3fff::1', 'ff02::1']) assert.equal(isPublicAddress(ip), false, ip);
});
