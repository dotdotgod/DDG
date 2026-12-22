import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import { once } from 'node:events';
import { mkdtemp, readdir, rm } from 'node:fs/promises';
import { createServer as httpServer } from 'node:http';
import { createConnection, createServer } from 'node:net';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { PassThrough } from 'node:stream';
import test from 'node:test';
import { runServiceBrowser } from './service-browser.mjs';
import { setTimeout as delay } from 'node:timers/promises';

const token = 'a'.repeat(64);
const serviceId = 'svc_00000000-0000-4000-8000-000000000001';
async function listen(server) {
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  return server.address().port;
}

test('service reports Fetch failure without treating canceled navigation or blocked traffic as engine failure', async () => {
  const input = new PassThrough();
  const ready = Promise.withResolvers();
  const codes = [];
  const disconnected = Promise.withResolvers();
  let fetchEvent;
  const run = runServiceBrowser(input, {
    onFailure: error => codes.push(error.message),
    afterNavigate: ready.resolve,
    pool: { async open({ onFetch }) {
      fetchEvent = onFetch;
      return { disconnected: disconnected.promise, close: disconnected.resolve, async send(method) {
        if (method === 'Target.getTargets') return { targetInfos: [{ type: 'page', targetId: 'page' }] };
        if (method === 'Target.attachToTarget') return { sessionId: 'page-session' };
      } };
    } },
  });
  input.write(JSON.stringify({ bridgePort: 5000, token, url: 'http://127.0.0.1:5001/',
    services: [{ serviceId, protocol: 'tcp', port: 5001 }] }) + '\n');
  try {
    await ready.promise;
    const params = { requestId: 'request', request: { url: 'https://127.0.0.1:5001/?secret' } };
    await fetchEvent('Fetch.requestPaused', params, 'page-session', async method => {
      assert.equal(method, 'Fetch.failRequest');
    });
    await fetchEvent('Fetch.requestPaused', params, 'page-session', async () => {
      throw Object.assign(new Error('secret'), { code: -32602 });
    });
    assert.deepEqual(codes, []);
    await fetchEvent('Fetch.requestPaused', params, 'page-session', async () => { throw new Error('secret'); });
    await run;
    assert.deepEqual(codes, ['FETCH_FAILED']);
  } finally { input.destroy(); }
});

test('real Chrome routes reload, tabs, worker and HMR, blocks public redirects, and cleans up on EOF', { timeout: 35_000 }, async () => {
  let localHits = 0;
  const local = httpServer((_req, res) => { localHits++; res.end('local'); });
  const port = await listen(local);
  const hmr = Promise.withResolvers();
  const guards = Promise.withResolvers();
  const reloaded = Promise.withResolvers();
  const secondTab = Promise.withResolvers();
  const popup = Promise.withResolvers();
  const worker = Promise.withResolvers();
  let pageLoads = 0;
  const done = Promise.withResolvers();
  const upgraded = new Set();
  const requests = [];
  const publicRedirect = Promise.withResolvers();
  let originAuthHits = 0;
  const publicFixture = httpServer((req, res) => {
    assert.equal(Object.hasOwn(req.headers, 'proxy-authorization'), false);
    assert.equal(Object.hasOwn(req.headers, 'authorization'), false);
    assert.equal(Object.hasOwn(req.headers, 'referer'), false);
    if (req.url === '/auth') {
      originAuthHits++;
      return res.writeHead(401, { 'WWW-Authenticate': 'Basic realm="DDG Service Browser"' }).end();
    }
    assert.equal(req.url, '/redirect');
    res.writeHead(302, {
      'Referrer-Policy': 'no-referrer', location: `http://127.0.0.1:${port}/public-redirect-arrived`,
    }).end();
    publicRedirect.resolve();
  });
  const publicPort = await listen(publicFixture);
  const remote = httpServer((req, res) => {
    assert.equal(Object.hasOwn(req.headers, 'proxy-authorization'), false);
    requests.push(req.url);
    if (req.url === '/mesh-redirect') return res.writeHead(302, { location: '/mesh-redirect-arrived' }).end();
    if (req.url === '/worker.js') {
      res.setHeader('content-type', 'text/javascript');
      return res.end("fetch('/worker-loaded')");
    }
    if (req.url === '/second-tab' || req.url === '/popup') {
      res.setHeader('content-type', 'text/html');
      return res.end(`<script>fetch('${req.url}-loaded')</script>`);
    }
    if (req.url !== '/') return res.end();
    res.setHeader('content-type', 'text/html');
    if (++pageLoads === 2) return res.end(`<script>
      const ws = new WebSocket('ws://127.0.0.1:${port}/hmr');
      ws.onmessage = () => fetch('/reload-loaded');
    </script>`);
    res.end(`<script>
      const ws = new WebSocket('ws://127.0.0.1:${port}/hmr');
      const wsDone = new Promise(resolve => ws.onmessage = ({data}) => fetch('/received-' + data).then(resolve));
      const iframe = document.createElement('iframe');
      iframe.src = 'data:text/html,' + encodeURIComponent('<img src="http://127.0.0.1:${port}/foreign">');
      const foreign = new Promise(resolve => iframe.onload = resolve);
      document.documentElement.append(iframe);
      Promise.all([foreign, wsDone, fetch('/mesh-redirect'), fetch('/private-redirect').catch(() => {}),
        fetch('https://127.0.0.1:${port}/secure').catch(() => {})]).then(() => fetch('/guards-done')).then(() => { window.guardsDone = true; });
      new Worker('/worker.js');
    </script>`);
  });
  remote.prependListener('request', (req, res) => {
    if (req.url === '/received-hmr') hmr.resolve();
    if (req.url === '/guards-done') guards.resolve();
    if (req.url === '/worker-loaded') worker.resolve();
    if (req.url === '/second-tab-loaded') secondTab.resolve();
    if (req.url === '/popup-loaded') popup.resolve();
    if (req.url === '/reload-loaded') reloaded.resolve();
    if (req.url === '/private-redirect') res.setHeader('location', 'http://rebound.invalid:' + port + '/private'), res.statusCode = 302;
  });
  remote.on('upgrade', (req, socket) => {
    assert.equal(Object.hasOwn(req.headers, 'proxy-authorization'), false);
    assert.equal(req.url, '/hmr');
    const accept = createHash('sha1').update(req.headers['sec-websocket-key'] + '258EAFA5-E914-47DA-95CA-C5AB0DC85B11').digest('base64');
    upgraded.add(socket);
    socket.once('close', () => { upgraded.delete(socket); if (pageLoads === 2 && !upgraded.size) done.resolve(); });
    socket.once('end', () => socket.destroy());
    socket.resume();
    socket.write('HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: ' + accept + '\r\n\r\n');
    socket.write(Buffer.from([0x81, 3, 104, 109, 114]));
  });
  const remotePort = await listen(remote);
  const bridgeSockets = new Set();
  const bridge = createServer(socket => {
    bridgeSockets.add(socket);
    socket.once('close', () => bridgeSockets.delete(socket));
    let text = '';
    function read(chunk) {
      text += chunk;
      if (!text.includes('\n')) return;
      socket.off('data', read);
      assert.equal(text, JSON.stringify({ token, serviceId }) + '\n');
      const upstream = createConnection(remotePort, '127.0.0.1', () => {
        socket.write(Buffer.from([1]));
        socket.pipe(upstream).pipe(socket);
      });
      upstream.on('error', () => socket.destroy());
      socket.once('close', () => upstream.destroy());
    }
    socket.on('data', read);
    socket.on('error', () => socket.destroy());
  });
  const bridgePort = await listen(bridge);
  const root = await mkdtemp(join(tmpdir(), 'ddg-service-test-'));
  const child = spawn(process.execPath, ['--input-type=module', '-e', `
    import { createConnection } from 'node:net';
    import assert from 'node:assert/strict';
    import { runServiceBrowser } from ${JSON.stringify(new URL('./service-browser.mjs', import.meta.url).href)};
    await runServiceBrowser(process.stdin, { headless: true, resolve: async host => {
      if (host === 'redirect.invalid') return [{ address: '93.184.216.34', family: 4 }];
      if (host === 'rebound.invalid') console.log('checked-redirect');
      return [{ address: '127.0.0.1', family: 4 }];
    }, dial: ({ host }) => {
      assert.equal(host, 'redirect.invalid');
      return createConnection(${publicPort}, '127.0.0.1');
    }, afterNavigate: async ({ send }, sessionId) => {
      const { targetId } = await send('Target.createTarget', { url: 'about:blank' });
      const { sessionId: publicSession } = await send('Target.attachToTarget', { targetId, flatten: true });
      const redirect = await send('Page.navigate', { url: 'http://redirect.invalid/redirect' }, publicSession);
      assert.equal(redirect.errorText, 'net::ERR_BLOCKED_BY_CLIENT');
      await send('Page.navigate', { url: 'http://redirect.invalid/auth' }, publicSession);
      console.log('blocked-public-redirect');
      const { frameTree } = await send('Page.getFrameTree', {}, sessionId);
      await send('Target.createTarget', { url: new URL('/second-tab', frameTree.frame.url).href });
      await send('Runtime.evaluate', { expression: "void window.open('/popup', '_blank')", userGesture: true }, sessionId);
      await send('Runtime.evaluate', { expression: "(async () => { while (!window.guardsDone) await new Promise(r => setTimeout(r, 50)); })()", awaitPromise: true }, sessionId);
      await send('Page.reload', {}, sessionId);
    } });
  `], { env: { ...process.env, TMPDIR: root }, stdio: ['pipe', 'pipe', 'inherit'] });
  const exited = once(child, 'close');
  const redirectChecked = new Promise(resolve => child.stdout.on('data', chunk => {
    if (chunk.toString().includes('checked-redirect')) resolve();
  }));
  const publicBlocked = new Promise(resolve => child.stdout.on('data', chunk => {
    if (chunk.toString().includes('blocked-public-redirect')) resolve();
  }));
  try {
    child.stdin.write(JSON.stringify({ bridgePort, token, url: `http://127.0.0.1:${port}/`,
      services: [{ serviceId, protocol: 'tcp', port }] }) + '\n');
    await Promise.race([
      Promise.all([hmr.promise, guards.promise, redirectChecked, publicRedirect.promise, publicBlocked]),
      exited.then(([code]) => { throw new Error(`Service entry exited early (${code})`); }),
      delay(15_000, null, { ref: false }).then(() => { throw new Error(`Chrome fixture did not finish: ${requests}`); }),
    ]);
    await Promise.race([Promise.all([secondTab.promise, popup.promise, worker.promise, reloaded.promise]),
      delay(10_000, null, { ref: false }).then(() => { throw new Error(`Tab/worker not loaded: ${requests}`); })]);
    const [profile] = (await readdir(root)).filter(name => name.startsWith('ddg-chrome-'));
    assert.match(profile, /^ddg-chrome-/);
    assert.ok(!(await readdir(join(root, profile))).includes('DevToolsActivePort'));
    assert.equal(localHits, 0);
    assert.equal(originAuthHits, 1);
    assert.ok(!requests.includes('/foreign'));
    assert.ok(!requests.includes('/private'));
    assert.ok(!requests.includes('/public-redirect-arrived'));
    assert.ok(requests.includes('/mesh-redirect-arrived'));
    assert.equal(pageLoads, 2);
    assert.equal(upgraded.size, 1);
    child.stdin.end();
    assert.deepEqual(await exited, [0, null]);
    await done.promise;
    assert.equal(bridgeSockets.size, 0);
    assert.deepEqual((await readdir(root)).filter(name => name.startsWith('ddg-chrome-')), []);
  } finally {
    child.stdin.end();
    await exited;
    for (const socket of [...bridgeSockets, ...upgraded]) socket.destroy();
    bridge.close();
    local.close();
    publicFixture.close();
    remote.close();
    await rm(root, { recursive: true, force: true });
  }
});
