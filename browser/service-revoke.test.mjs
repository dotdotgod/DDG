import assert from 'node:assert/strict';
import { randomBytes, randomUUID } from 'node:crypto';
import { once } from 'node:events';
import { mkdtemp, rm } from 'node:fs/promises';
import { createServer as httpServer } from 'node:http';
import { createConnection, createServer } from 'node:net';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { PassThrough } from 'node:stream';
import test from 'node:test';
import { setTimeout as delay } from 'node:timers/promises';
import { runServiceBrowser } from './service-browser.mjs';
import { startTwin } from './test/service-twin.mjs';

const id = () => `svc_${randomUUID()}`;
const frame = revoke => JSON.stringify({ revoke }) + '\n';
const grantFrame = ({ serviceId, protocol, port }) => JSON.stringify({ grant: { port, serviceId, protocol } }) + '\n';
async function listen(server) {
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  return server.address().port;
}
async function until(check) {
  const deadline = Date.now() + 5000;
  do {
    if (await check()) return;
    await delay(25);
  } while (Date.now() < deadline);
  assert.fail('Expected browser state did not arrive');
}

test('headless: grants during startup and in a live browser; revoke independently without restart', { timeout: 30_000 }, async t => {
  const root = await mkdtemp(join(tmpdir(), 'ddg-service-revoke-'));
  const cleanup = [() => rm(root, { recursive: true, force: true })];
  t.after(async () => { for (const close of cleanup.reverse()) await close(); });
  const token = randomBytes(32).toString('hex');
  async function twin(marker) {
    const fixture = await startTwin(marker);
    cleanup.push(fixture.close);
    return fixture;
  }
  const a = await twin('REMOTE-A');
  const b = await twin('REMOTE-B');
  const c = await twin('REMOTE');
  const local = await twin('LOCAL');
  const localB = await twin('LOCAL');
  const A = { serviceId: id(), protocol: 'tcp', port: local.port };
  const B = { serviceId: id(), protocol: 'tcp', port: localB.port };
  const C = { serviceId: id(), protocol: 'tcp', port: c.port };
  const aUrl = `http://127.0.0.1:${A.port}/`;
  const bUrl = `http://127.0.0.1:${B.port}/`;
  const cUrl = `http://127.0.0.1:${C.port}/`;
  const publicFixture = httpServer((req, res) => {
    if (req.url === '/redirect') return res.writeHead(302, { location: bUrl, 'Referrer-Policy': 'no-referrer' }).end();
    res.end('PUBLIC');
  });
  const publicPort = await listen(publicFixture);
  cleanup.push(() => new Promise(resolve => { publicFixture.close(resolve); publicFixture.closeAllConnections(); }));
  const sockets = new Set();
  const counts = new Map([A, B, C].map(({ serviceId }) => [serviceId, 0]));
  const waitingForAck = Promise.withResolvers();
  const pendingClosed = Promise.withResolvers();
  let stallA = false;
  const bridge = createServer(socket => {
    sockets.add(socket);
    socket.on('error', () => socket.destroy());
    socket.once('close', () => sockets.delete(socket));
    let partial = '';
    socket.on('data', function handshake(chunk) {
      partial += chunk;
      if (!partial.endsWith('\n')) return;
      socket.off('data', handshake);
      const request = JSON.parse(partial);
      assert.equal(request.token, token);
      assert.ok(counts.has(request.serviceId));
      counts.set(request.serviceId, counts.get(request.serviceId) + 1);
      if (request.serviceId === A.serviceId && stallA) {
        socket.once('close', pendingClosed.resolve);
        waitingForAck.resolve();
        return;
      }
      const twin = request.serviceId === A.serviceId ? a : request.serviceId === B.serviceId ? b : c;
      const upstream = createConnection(twin.port, '127.0.0.1', () => {
        socket.write(Buffer.from([1]));
        socket.pipe(upstream).pipe(socket);
      });
      upstream.on('error', () => socket.destroy());
      socket.once('close', () => upstream.destroy());
    });
  });
  const bridgePort = await listen(bridge);
  cleanup.push(() => new Promise(resolve => { bridge.close(resolve); for (const socket of sockets) socket.destroy(); }));
  const boot = JSON.stringify({ bridgePort, token, url: aUrl, services: [A] }) + '\n';
  const input = new PassThrough();
  const ready = Promise.withResolvers();
  const run = runServiceBrowser(input, {
    headless: true,
    resolve: async host => host === 'public.invalid' ? [{ address: '93.184.216.34' }] : [],
    dial: ({ host }) => { assert.equal(host, 'public.invalid'); return createConnection(publicPort, '127.0.0.1'); },
    afterNavigate: (...args) => ready.resolve(args),
  });
  cleanup.push(async () => { input.end(); await run; });
  input.write(boot.slice(0, 10));
  const startupGrant = grantFrame(C);
  input.write(boot.slice(10) + startupGrant.slice(0, 30));
  await new Promise(resolve => setImmediate(resolve));
  input.write(startupGrant.slice(30));
  const [{ send }, aSession] = await Promise.race([ready.promise, run.then(() => assert.fail('App closed before ready'))]);
  async function tab(url) {
    const { targetId } = await send('Target.createTarget', { url: 'about:blank' });
    const { sessionId } = await send('Target.attachToTarget', { targetId, flatten: true });
    assert.equal((await send('Page.navigate', { url }, sessionId)).errorText, undefined);
    return sessionId;
  }
  async function evaluate(session, expression) {
    const { result, exceptionDetails } = await send('Runtime.evaluate', { expression, awaitPromise: true, returnByValue: true }, session);
    assert.equal(exceptionDetails, undefined);
    return result.value;
  }
  const cSession = await tab(cUrl);
  assert.equal(await evaluate(cSession, 'readState().then(s => s.marker)'), 'REMOTE');
  const publicSession = await tab('http://public.invalid/');
  const { targetId } = await send('Target.createTarget', { url: 'about:blank' });
  const { sessionId: bSession } = await send('Target.attachToTarget', { targetId, flatten: true });
  const navigateB = () => send('Page.navigate', { url: bUrl }, bSession);
  assert.ok((await navigateB()).errorText);
  assert.equal(counts.get(B.serviceId), 0);
  const grant = grantFrame(B);
  input.write(grant.slice(0, 20));
  assert.ok((await navigateB()).errorText);
  assert.equal(counts.get(B.serviceId), 0);
  input.write(grant.slice(20));
  assert.equal((await navigateB()).errorText, undefined);
  const bBeforeRedirect = counts.get(B.serviceId);
  assert.equal((await send('Page.navigate', { url: 'http://public.invalid/redirect' }, aSession)).errorText, 'net::ERR_BLOCKED_BY_CLIENT');
  assert.equal(counts.get(B.serviceId), bBeforeRedirect);
  assert.equal((await send('Page.navigate', { url: aUrl }, aSession)).errorText, undefined);
  await until(async () => await evaluate(aSession, 'window.hmrCount > 0') && await evaluate(bSession, 'window.hmrCount > 0'));
  assert.equal(await evaluate(publicSession, 'document.body.textContent.trim()'), 'PUBLIC');
  stallA = true;
  await evaluate(aSession, `void (window.pending = fetch('/wait', { cache: 'no-store' }).then(r => r.ok, () => false))`);
  await waitingForAck.promise;
  const before = counts.get(A.serviceId);
  const revoke = frame(A.serviceId);
  input.write(revoke.slice(0, 12));
  assert.equal(a.stats().activeWs, 1);
  input.write(revoke.slice(12) + revoke);
  await pendingClosed.promise;
  await until(() => a.stats().activeWs === 0);
  assert.equal(await evaluate(aSession, 'window.pending'), false);
  assert.equal(await evaluate(aSession, `fetch('/new').then(r => r.ok, () => false)`), false);
  assert.equal(counts.get(A.serviceId), before);
  assert.equal(await evaluate(bSession, 'readState().then(s => s.marker)'), 'REMOTE-B');
  const hmr = await evaluate(bSession, 'window.hmrCount');
  await until(async () => await evaluate(bSession, `window.hmrCount > ${hmr}`));
  assert.equal(await evaluate(publicSession, `fetch('/new').then(r => r.text())`), 'PUBLIC');
  assert.deepEqual(local.stats(), { httpHits: 0, wsHits: 0, activeWs: 0 });
  input.write(frame(B.serviceId));
  await until(() => b.stats().activeWs === 0);
  const bAfterRevoke = counts.get(B.serviceId);
  assert.ok((await navigateB()).errorText);
  assert.equal(counts.get(B.serviceId), bAfterRevoke);
  assert.deepEqual(localB.stats(), { httpHits: 0, wsHits: 0, activeWs: 0 });
  assert.equal(await evaluate(cSession, 'readState().then(s => s.marker)'), 'REMOTE');
  input.write(grantFrame({ ...B, serviceId: id() }));
  await run;
  await until(() => c.stats().activeWs === 0 && sockets.size === 0);
});

test('bootstrap rejects mesh TLS and UDP; malformed or out-of-catalog control fails closed', async () => {
  const A = { serviceId: id(), protocol: 'tcp', port: 4321 };
  const boot = { bridgePort: 4322, token: 'a'.repeat(64), url: 'https://localhost:4321/', services: [A] };
  async function start(config, control = '') {
    const input = new PassThrough();
    const run = runServiceBrowser(input, { headless: true, afterNavigate: () => assert.fail('Unexpected navigation') });
    input.write(JSON.stringify(config) + '\n' + control);
    return run;
  }
  await assert.rejects(start(boot), /Mesh TLS/);
  await assert.rejects(start({ ...boot, services: [{ ...A, protocol: 'udp' }] }), /approved service catalog/);
  const B = { serviceId: id(), protocol: 'tcp', port: 4323 };
  const valid = grantFrame(B);
  await assert.rejects(start(boot, valid), /Mesh TLS/);
  for (const invalid of [frame(id()), '{"revoke":"' + A.serviceId + '","extra":1}\n',
    '{"revoke":"' + A.serviceId + '","revoke":"' + A.serviceId + '"}\n', ' '.repeat(257),
    valid.replace('"tcp"', '"udp"'), valid.replace('4323', '65536'), valid.replace(B.serviceId, 'invalid'),
    valid.replace('"tcp"', '"tcp","protocol":"tcp"'), valid.replace('"tcp"', '"tcp","extra":1'),
    valid.replace('"protocol":"tcp"', '"port":4323'), valid.replace('}}', '},"grant":{}}'),
    valid + valid, grantFrame({ ...B, port: A.port }), grantFrame({ ...B, serviceId: A.serviceId }),
    frame(A.serviceId) + grantFrame({ ...B, port: A.port }),
    valid + frame(B.serviceId) + grantFrame({ ...B, port: 4324 }),
  ]) {
    await start(boot, invalid);
  }
});
