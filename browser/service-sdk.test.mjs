import assert from 'node:assert/strict';
import { once } from 'node:events';
import { createServer } from 'node:net';
import test from 'node:test';
import { createServiceBridge } from './service-sdk.mjs';

const token = 'a'.repeat(64);
const serviceId = 'svc_00000000-0000-4000-8000-000000000001';
const service = { serviceId, protocol: 'tcp', port: 4321 };

test('SDK exposes only list/connect and negotiates exactly one ACK byte before raw duplex', { timeout: 5000 }, async t => {
  const requests = [];
  let behavior = 'ok';
  const server = createServer(socket => {
    socket.on('error', () => {});
    socket.once('data', line => {
      assert.equal(line.toString(), JSON.stringify({ token, serviceId }) + '\n');
      requests.push(behavior);
      if (behavior === 'eof') return socket.end();
      if (behavior === 'no') return socket.end(Buffer.from([2]));
      if (behavior === 'pending') return;
      socket.write(Buffer.from([1, 65]));
      socket.pipe(socket);
    });
  });
  server.listen(0, '127.0.0.1');
  t.after(() => server.close());
  await once(server, 'listening');
  const bridge = createServiceBridge({ bridgePort: server.address().port, token, services: [service] });
  t.after(() => bridge.close());
  const { sdk } = bridge;
  assert.deepEqual(Object.keys(sdk), ['list', 'connect']);
  const list = sdk.list();
  list[0].port = 7;
  assert.deepEqual(sdk.list(), [service]);
  for (const key of ['port', 'protocol', 'host', 'parentId', 'generation', Symbol()]) {
    await assert.rejects(sdk.connect({ serviceId, [key]: 'extra' }), /only/);
  }
  await assert.rejects(sdk.connect({ serviceId: serviceId.replace(/1$/, '2') }), /unavailable/);
  assert.deepEqual(requests, []);
  const socket = await sdk.connect({ serviceId });
  assert.equal((await once(socket, 'data'))[0].toString(), 'A');
  socket.write('raw');
  assert.equal((await once(socket, 'data'))[0].toString(), 'raw');
  for (behavior of ['no', 'eof']) await assert.rejects(sdk.connect({ serviceId }), /refused or disconnected/);
  behavior = 'pending';
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const timedOut = assert.rejects(sdk.connect({ serviceId }), /disconnected/);
  t.mock.timers.tick(35_000);
  await timedOut;
  t.mock.timers.reset();
  const stopped = once(socket, 'close');
  const pending = assert.rejects(sdk.connect({ serviceId }), /disconnected/);
  bridge.close();
  await Promise.all([stopped, pending]);
  assert.deepEqual(sdk.list(), []);
});

test('revocation cuts pending and acknowledged sockets for only the selected ID', { timeout: 5000 }, async t => {
  const sibling = { ...service, serviceId: serviceId.replace(/1$/, '2'), port: 4322 };
  const pendingSeen = Promise.withResolvers();
  let aConnections = 0;
  const server = createServer(socket => socket.once('data', line => {
    const frame = JSON.parse(line);
    assert.equal(frame.token, token);
    if (frame.serviceId === serviceId && ++aConnections === 2) return pendingSeen.resolve();
    socket.write(Buffer.from([1]));
    socket.pipe(socket);
  }));
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  const bridge = createServiceBridge({ bridgePort: server.address().port, token, services: [sibling] });
  t.after(() => { bridge.close(); server.close(); });
  assert.equal(bridge.sdk.grant, undefined);
  await assert.rejects(bridge.sdk.connect({ serviceId }), /unavailable/);
  bridge.grant(service);
  assert.deepEqual(bridge.sdk.list(), [sibling, service]);
  assert.throws(() => bridge.grant(service), /approved service catalog/);
  const a = await bridge.sdk.connect({ serviceId });
  const b = await bridge.sdk.connect({ serviceId: sibling.serviceId });
  const pending = assert.rejects(bridge.sdk.connect({ serviceId }), /disconnected/);
  await pendingSeen.promise;
  const closed = once(a, 'close');
  bridge.revoke(serviceId);
  bridge.revoke(serviceId);
  await Promise.all([closed, pending]);
  assert.deepEqual(bridge.sdk.list(), [sibling]);
  assert.throws(() => bridge.grant({ ...service, port: 4323 }), /approved service catalog/);
  assert.throws(() => bridge.grant({ ...service, serviceId: serviceId.replace(/1$/, '3') }), /approved service catalog/);
  await assert.rejects(bridge.sdk.connect({ serviceId }), /unavailable/);
  b.write('survives');
  assert.equal((await once(b, 'data'))[0].toString(), 'survives');
  assert.equal(aConnections, 2);
});
