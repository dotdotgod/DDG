import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { once } from 'node:events';
import { createServer } from 'node:net';
import test from 'node:test';
import { runManagedWasm } from './managed-runtime.mjs';
import { createServiceBridge } from './service-sdk.mjs';

const serviceId = 'svc_00000000-0000-4000-8000-000000000001';
const context = { packageId: 'fixture', instanceId: 'app-1', parentSessionId: 'parent', generation: 2 };
const text = value => [...Buffer.from(value)];
const name = value => [value.length, ...text(value)];
const section = (id, body) => [id, body.length, ...body];

function moduleBytes({ memory = [1, 1, 1], table, wasi = false, code = [0, 0x20, 0, 0x0b], response = [0, 0x20, 0, 0x0b] } = {}) {
  // Two (i32) -> i32 transforms. The default leaves memory intact and returns its input length.
  return Uint8Array.from([
    0, 97, 115, 109, 1, 0, 0, 0,
    ...section(1, [1, 0x60, 1, 0x7f, 1, 0x7f]),
    ...(wasi ? section(2, [1, ...name('wasi_snapshot_preview1'), ...name('fd_write'), 0, 0]) : []),
    ...section(3, [2, 0, 0]),
    ...(table ? section(4, table) : []),
    ...section(5, [1, ...memory]),
    ...section(7, [3, ...name('memory'), 2, 0, ...name('request'), 0, 0, ...name('response'), 0, 1]),
    ...section(10, [2, code.length, ...code, response.length, ...response]),
  ]);
}

function launch(bytes = moduleBytes()) {
  const approval = { ...context, digest: createHash('sha256').update(bytes).digest('hex') };
  return {
    context, bytes, approval, input: Uint8Array.from(text('hello')),
    verifyApproval: (value, scope) => value === approval && scope.serviceId === serviceId,
    sdk: { list: () => [{ serviceId, protocol: 'tcp' }], connect: () => assert.fail('no service connection expected') },
    serviceId, signal: new AbortController().signal,
  };
}

async function fixture(t, handle) {
  const token = '01'.repeat(32);
  const opened = Promise.withResolvers();
  const disconnected = Promise.withResolvers();
  let socket;
  const server = createServer({ allowHalfOpen: true }, stream => {
    socket = stream;
    stream.once('close', disconnected.resolve);
    stream.on('error', () => {});
    let buffer = Buffer.alloc(0);
    function bootstrap(chunk) {
      buffer = Buffer.concat([buffer, chunk]);
      const newline = buffer.indexOf(10);
      if (newline < 0) return;
      assert.deepEqual(JSON.parse(buffer.subarray(0, newline)), { token, serviceId });
      assert.equal(buffer.length, newline + 1);
      stream.off('data', bootstrap);
      handle(stream, opened.resolve);
      stream.write(Buffer.of(1));
    }
    stream.on('data', bootstrap);
  }).listen(0, '127.0.0.1');
  await once(server, 'listening');
  const bridge = createServiceBridge({ bridgePort: server.address().port, token, services: [{ serviceId, protocol: 'tcp', port: 8000 }] });
  t.after(async () => {
    bridge.close();
    socket?.destroy();
    await new Promise(resolve => server.close(resolve));
  });
  return { sdk: bridge.sdk, opened: opened.promise, disconnected: disconnected.promise };
}

test('runs exact approved Wasm snapshot and transforms the TCP response', async t => {
  // response stores '!' at offset zero before returning its input length.
  const options = launch(moduleBytes({ response: [0, 0x41, 0, 0x41, 33, 0x3a, 0, 0, 0x20, 0, 0x0b] }));
  const { sdk } = await fixture(t, stream => {
    const request = [];
    stream.on('data', chunk => request.push(chunk));
    stream.on('end', () => stream.end(Buffer.concat(request)));
  });
  options.sdk = sdk;
  const running = runManagedWasm(options);
  options.bytes.fill(0);
  assert.equal(Buffer.from(await running).toString(), '!ello');
});

test('fails closed on tampering, stale parent generation, unauthenticated approval or unlisted service', async () => {
  const tampered = launch();
  tampered.bytes[0] = 1;
  await assert.rejects(runManagedWasm(tampered), /does not match/);
  await assert.rejects(runManagedWasm({ ...launch(), context: { ...context, generation: 3 } }), /does not match/);
  await assert.rejects(runManagedWasm({ ...launch(), verifyApproval: () => false }), /approval denied/);
  await assert.rejects(runManagedWasm({ ...launch(), sdk: { list: () => [] } }), /not approved/);
});

test('denies WASI, tables, shared/unbounded/oversized memory, and malformed Wasm before any SDK connection', async () => {
  const cases = [
    [moduleBytes({ wasi: true }), /imports/],
    [moduleBytes({ table: [1, 0x70, 0, 1] }), /tables/],
    [moduleBytes({ memory: [3, 1, 2] }), /non-shared/],
    [moduleBytes({ memory: [0, 1] }), /explicit maximum/],
    [moduleBytes({ memory: [1, 1, 5] }), /memory exceeds/],
    [moduleBytes().subarray(0, -1), /Truncated/],
    [moduleBytes({ code: [0, 0x41, 0x7f, 0x0b] }), /output length/],
  ];
  for (const [bytes, error] of cases) await assert.rejects(runManagedWasm(launch(bytes)), error);
});

test('watchdog terminates a looping Wasm worker before service connect', { timeout: 8_000 }, async () => {
  const code = [0, 0x03, 0x40, 0x0c, 0, 0x0b, 0x41, 0, 0x0b];
  await assert.rejects(runManagedWasm(launch(moduleBytes({ code }))), /deadline exceeded/);
});

test('revocation closes an active SDK stream, with no response returned', async t => {
  const controller = new AbortController();
  const { sdk, opened, disconnected } = await fixture(t, (stream, ready) => {
    stream.once('data', ready);
    stream.once('end', () => stream.end());
  });
  const running = runManagedWasm({ ...launch(), sdk, signal: controller.signal });
  const revoked = assert.rejects(running, /approval revoked/);
  await opened;
  controller.abort();
  await revoked;
  await disconnected;
});

test('revocation discards a pending SDK connection even when it resolves late', async () => {
  const controller = new AbortController();
  const options = launch();
  const connecting = Promise.withResolvers();
  const connection = Promise.withResolvers();
  const destroyed = Promise.withResolvers();
  options.sdk.connect = request => {
    assert.deepEqual(request, { serviceId });
    connecting.resolve();
    return connection.promise;
  };
  const rejected = assert.rejects(runManagedWasm({ ...options, signal: controller.signal }), /approval revoked/);
  await connecting.promise;
  controller.abort();
  await rejected;
  connection.resolve({ destroy: destroyed.resolve });
  await destroyed.promise;
});

test('rejects oversized input and service response', async t => {
  await assert.rejects(runManagedWasm({ ...launch(), input: new Uint8Array(65_537) }), /oversized/);
  const { sdk } = await fixture(t, stream => {
    stream.resume();
    stream.once('end', () => stream.end(Buffer.alloc(65_537)));
  });
  await assert.rejects(runManagedWasm({ ...launch(), sdk }), /response exceeds limit/);
});
