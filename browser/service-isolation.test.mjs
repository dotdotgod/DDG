import assert from 'node:assert/strict';
import { randomBytes, randomUUID } from 'node:crypto';
import { on, once } from 'node:events';
import { mkdtemp, readdir, rm } from 'node:fs/promises';
import { createConnection, createServer } from 'node:net';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { PassThrough } from 'node:stream';
import test from 'node:test';
import { setTimeout as delay } from 'node:timers/promises';
import { runServiceBrowser } from './service-browser.mjs';
import { startTwin } from './test/service-twin.mjs';

async function startBridge(remotePort) {
  const token = randomBytes(32).toString('hex');
  const serviceId = `svc_${randomUUID()}`;
  const frame = JSON.stringify({ token, serviceId });
  const sockets = new Set();
  let refused = 0;
  const server = createServer(socket => {
    sockets.add(socket);
    socket.on('error', () => socket.destroy());
    socket.once('close', () => sockets.delete(socket));
    let partial = '';
    socket.on('data', function handshake(chunk) {
      partial += chunk;
      if (!partial.includes('\n')) return;
      socket.off('data', handshake);
      if (partial !== frame + '\n') {
        refused++;
        return socket.destroy();
      }
      const upstream = createConnection(remotePort, '127.0.0.1', () => {
        socket.write(Buffer.from([1]));
        socket.pipe(upstream).pipe(socket);
      });
      upstream.on('error', () => socket.destroy());
      socket.once('close', () => upstream.destroy());
    });
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  let closed;
  return {
    bootstrap: { bridgePort: server.address().port, token }, serviceId,
    refused: () => refused,
    close() {
      return closed ??= new Promise(resolve => {
        server.close(resolve);
        for (const socket of sockets) socket.destroy();
      });
    },
  };
}

async function until(label, check) {
  const end = Date.now() + 5_000;
  do {
    if (await check()) return;
    await delay(50);
  } while (Date.now() < end);
  assert.fail(`Timed out waiting for ${label}`);
}

test('service twin acknowledges a client WebSocket close', { timeout: 5_000 }, async t => {
  const twin = await startTwin('REMOTE');
  t.after(twin.close);
  const ws = new WebSocket(`ws://127.0.0.1:${twin.port}/hmr`);
  let count = 0;
  for await (const [message] of on(ws, 'message', { signal: t.signal })) {
    assert.equal(message.data, 'REMOTE');
    if (++count === 4) break;
  }
  assert.equal(twin.stats().activeWs, 1);

  const closed = once(ws, 'close', { signal: AbortSignal.timeout(1_000) });
  ws.close();
  const [event] = await closed;
  assert.equal(event.wasClean, true);
  await until('fixture WebSocket disconnect', () => twin.stats().activeWs === 0);
});

test('same-origin service browsers isolate profiles and survive loss independently', { timeout: 45_000 }, async t => {
  const cleanup = [];
  t.after(async () => {
    for (const close of cleanup.reverse()) await close();
  });
  const root = await mkdtemp(join(tmpdir(), 'ddg-service-isolation-'));
  const previousTmp = process.env.TMPDIR;
  process.env.TMPDIR = root;
  cleanup.push(async () => {
    if (previousTmp === undefined) delete process.env.TMPDIR;
    else process.env.TMPDIR = previousTmp;
    await rm(root, { recursive: true, force: true });
  });
  async function twin(marker) {
    const fixture = await startTwin(marker);
    cleanup.push(fixture.close);
    return fixture;
  }
  const local = await twin('LOCAL');
  const { port } = local;
  const url = `http://127.0.0.1:${port}/`;

  async function open(remote) {
    const bridge = await startBridge(remote.port);
    cleanup.push(bridge.close);
    const input = new PassThrough();
    const ready = Promise.withResolvers();
    const run = runServiceBrowser(input, {
      headless: true,
      resolve: async () => [{ address: '127.0.0.1', family: 4 }],
      dial: () => { assert.fail('Unexpected public dial'); },
      afterNavigate: (chrome, sessionId) => ready.resolve({ chrome, sessionId }),
    });
    const close = () => { input.end(); return run; };
    cleanup.push(() => close().catch(() => {}));
    input.write(JSON.stringify({ ...bridge.bootstrap, url, services: [{ serviceId: bridge.serviceId, protocol: 'tcp', port }] }) + '\n');
    const { chrome, sessionId } = await Promise.race([ready.promise, run.then(() => {
      throw new Error('Service browser exited before becoming ready');
    })]);
    const send = (method, params) => chrome.send(method, params, sessionId);
    async function evaluate(expression) {
      const result = await send('Runtime.evaluate', { expression, returnByValue: true, awaitPromise: true });
      assert.ok(!result.exceptionDetails, 'Fixture JavaScript failed');
      return result.result.value;
    }
    return { bridge, close, send, evaluate };
  }
  const state = browser => browser.evaluate(`(async () => ({
    ...(await readState()), storage: localStorage.getItem('twin')
  }))()`);
  const writeState = (browser, marker) => browser.evaluate(`
    document.cookie = 'twin=${marker}; Path=/'; localStorage.setItem('twin', '${marker}');
  `);
  const loaded = (browser, marker) => until(`${marker} API and HMR`, () => browser.evaluate(`
    document.querySelector('#api')?.textContent === 'API: ${marker}' && window.hmrCount > 0
  `));

  const remoteA = await twin('REMOTE-A');
  const remoteB = await twin('REMOTE-B');
  const a = await open(remoteA);
  await loaded(a, 'REMOTE-A');
  assert.deepEqual(await state(a), { marker: 'REMOTE-A', cookie: null, storage: null });
  await writeState(a, 'REMOTE-A');
  const [profileA] = await readdir(root);
  assert.match(profileA, /^ddg-chrome-/);

  // A stays live, with saved state, while B starts at the exact same origin.
  const b = await open(remoteB);
  await loaded(b, 'REMOTE-B');
  assert.deepEqual(await state(b), { marker: 'REMOTE-B', cookie: null, storage: null });
  await writeState(b, 'REMOTE-B');
  assert.deepEqual(await state(a), { marker: 'REMOTE-A', cookie: 'REMOTE-A', storage: 'REMOTE-A' });
  const profiles = await readdir(root);
  assert.equal(profiles.length, 2);
  assert.ok(profiles.includes(profileA));
  const profileB = profiles.find(profile => profile !== profileA);
  assert.match(profileB, /^ddg-chrome-/);
  for (const profile of profiles) assert.ok(!(await readdir(join(root, profile))).includes('DevToolsActivePort'));

  await a.evaluate(`historyMarker = 'SPA'; document.querySelector('#settings').click()`);
  assert.equal(await a.evaluate('location.pathname'), '/settings');
  assert.equal((await state(a)).marker, 'REMOTE-A');
  const nav = await a.send('Page.navigate', { url: new URL('/settings', url).href });
  assert.equal(nav.errorText, undefined);
  assert.ok(nav.loaderId, 'Expected a full document navigation');
  assert.equal(await a.evaluate('typeof window.historyMarker'), 'undefined');
  await loaded(a, 'REMOTE-A');
  assert.deepEqual(await a.evaluate(`new Promise((resolve, reject) => {
    const xhr = new XMLHttpRequest();
    xhr.open('GET', '/state'); xhr.responseType = 'json';
    xhr.onload = () => resolve(xhr.response); xhr.onerror = reject; xhr.send();
  })`), { marker: 'REMOTE-A', cookie: 'REMOTE-A' });

  await until('one live WebSocket per browser', () => remoteA.stats().activeWs === 1 && remoteB.stats().activeWs === 1);
  await a.bridge.close();
  await until('A WebSocket disconnect', async () => remoteA.stats().activeWs === 0 &&
    await a.evaluate(`document.querySelector('#hmr').textContent === 'HMR: disconnected'`));
  assert.equal(await a.evaluate(`readState().then(() => 'reached server', () => 'unavailable')`), 'unavailable');
  await a.close();
  assert.deepEqual(await readdir(root), [profileB]);

  const count = await b.evaluate('window.hmrCount');
  await until('B WebSocket update after A loss', () => b.evaluate(`window.hmrCount > ${count}`));
  assert.deepEqual(await state(b), { marker: 'REMOTE-B', cookie: 'REMOTE-B', storage: 'REMOTE-B' });
  await b.close();
  await until('B WebSocket disconnect', () => remoteB.stats().activeWs === 0);
  assert.deepEqual(await readdir(root), []);
  assert.deepEqual(local.stats(), { httpHits: 0, wsHits: 0, activeWs: 0 });
  assert.equal(a.bridge.refused() + b.bridge.refused(), 0);
});
