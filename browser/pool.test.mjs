import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { EventEmitter, once } from 'node:events';
import { mkdtemp, readdir, rm } from 'node:fs/promises';
import { createServer as httpServer } from 'node:http';
import { createConnection, createServer } from 'node:net';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { createInterface } from 'node:readline';
import { PassThrough } from 'node:stream';
import test from 'node:test';
import { setTimeout as delay } from 'node:timers/promises';
import { createEmbeddedView } from './embedded.mjs';
import { BrowserFailure, launchChromePool } from './runtime.mjs';
import { runBrowserPool } from './service-browser.mjs';

async function listen(server, t) {
  t.after(() => new Promise(resolve => {
    server.close(resolve);
    server.closeAllConnections?.();
  }));
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  return server.address().port;
}

async function until(check, message) {
  const deadline = Date.now() + 8000;
  while (Date.now() < deadline) {
    const result = await check();
    if (result) return result;
    await delay(25);
  }
  assert.fail(typeof message === 'function' ? message() : message);
}

const viewport = { width: 400, height: 300 };

function diagnosticPool(engine) {
  const input = new PassThrough();
  const output = new PassThrough();
  const records = [];
  const lines = createInterface({ input: output });
  lines.on('line', line => records.push(line));
  const run = runBrowserPool(input, output, () => engine);
  return { input, output, records, run };
}

test('shared startup failure sends a safe record to each pending child before teardown', async () => {
  const launch = Promise.withResolvers();
  const { input, output, records, run } = diagnosticPool(launch.promise);
  input.write('1\tO\t{"remote":false}\n2\tO\t{"remote":true}\n');
  launch.reject(new BrowserFailure('CHROME_LAUNCH_FAILED', new Error('/private/profile https://secret/?token=hidden')));
  try {
    await assert.rejects(run, { diagnostic: 'CHROME_LAUNCH_FAILED' });
    assert.deepEqual(records.sort(), ['1\tE\tCHROME_LAUNCH_FAILED', '2\tE\tCHROME_LAUNCH_FAILED']);
  } finally { output.end(); }
});

test('pool diagnoses malformed bootstrap/control, queue overflow, capacity and engine loss', async () => {
  const engine = Promise.withResolvers();
  const disconnected = Promise.withResolvers();
  const { input, output, records, run } = diagnosticPool(engine.promise);
  const send = line => input.write(line + '\n');
  send('1\tO\t{"remote":false,"token":"private"}');
  send('2\tO\t{"remote":true}');
  send('2\tD\t{"url":"https://secret/?token=private"}');
  send('3\tO\t{"remote":false}');
  send('3\tD\tprivate-url');
  send('4\tO\t{"remote":false}');
  for (let i = 0; i < 129; i++) send('4\tD\t{"view":{"op":"new"}}');
  engine.resolve({ open: async () => { throw new Error('private-cdp-text'); }, close() {}, disconnected: disconnected.promise });
  const expected = ['1\tE\tINVALID_BOOTSTRAP', '2\tE\tINVALID_BOOTSTRAP', '3\tE\tINVALID_CONTROL',
    '4\tE\tCONTROL_QUEUE_OVERFLOW'];
  try {
    await until(() => expected.every(line => records.includes(line)), 'missing early diagnostics');
    for (let id = 5; id <= 133; id++) send(`${id}\tO\t{"remote":true}`);
    expected.push('133\tE\tPOOL_LIMIT_EXCEEDED');
    disconnected.resolve();
    await assert.rejects(run, { diagnostic: 'CHROME_DISCONNECTED' });
    for (let id = 5; id <= 132; id++) expected.push(`${id}\tE\tCHROME_DISCONNECTED`);
    assert.deepEqual(records.sort(), expected.sort());
  } finally { input.destroy(); output.end(); }
});

function evaluate(chrome, session, expression) {
  return chrome.send('Runtime.evaluate', { expression, returnByValue: true, awaitPromise: true }, session)
    .then(({ result, exceptionDetails }) => { assert.equal(exceptionDetails, undefined, result.description); return result.value; });
}

async function attach(chrome, targetId) {
  return (await chrome.send('Target.attachToTarget', { targetId })).sessionId;
}

test('real shared Chrome isolates CDP sessions, storage and focused input; a hidden probe never captures', { timeout: 25_000 }, async t => {
  const port = await listen(httpServer((_req, res) => {
    res.setHeader('Content-Type', 'text/html');
    res.end('<title>fixture</title><input id="text" value=""><p id="value">fixture</p>');
  }), t);
  const pool = await launchChromePool();
  t.after(() => pool.close());
  const a = await pool.open();
  const b = await pool.open();
  const list = async chrome => (await chrome.send('Target.getTargets')).targetInfos.filter(info => info.type === 'page');
  const [at, bt] = await Promise.all([list(a), list(b)]).then(sets => sets.map(([info, ...rest]) => {
    assert.equal(rest.length, 0);
    return info.targetId;
  }));
  assert.notEqual(at, bt);
  const [as, bs] = await Promise.all([attach(a, at), attach(b, bt)]);
  await assert.rejects(a.send('Target.attachToTarget', { targetId: bt }), /outside browser context/);
  await assert.rejects(a.send('Runtime.evaluate', { expression: '1' }, bs), /outside browser context/);
  let seenForeign = false;
  let ownEvents = 0;
  a.onEvent((method, params, session) => {
    seenForeign ||= session === bs || params?.targetInfo?.targetId === bt || params?.targetId === bt || params?.sessionId === bs;
    if (method === 'Page.frameNavigated' && session === as) ownEvents++;
  });
  await Promise.all([a.send('Page.enable', {}, as), b.send('Page.enable', {}, bs)]);
  const url = `http://127.0.0.1:${port}/`;
  await Promise.all([a.send('Page.navigate', { url }, as), b.send('Page.navigate', { url }, bs)]);
  await until(() => ownEvents > 0, 'own session navigation event missing');
  await evaluate(a, as, "document.cookie='owner=A'; localStorage.owner='A'");
  assert.deepEqual(await evaluate(b, bs, '[document.cookie,localStorage.getItem("owner")]'), ['', null]);
  await evaluate(b, bs, "document.cookie='owner=B'; localStorage.owner='B'");
  assert.deepEqual(await evaluate(a, as, '[document.cookie,localStorage.owner]'), ['owner=A', 'A']);

  function view(chrome, target) {
    const records = [];
    const channel = new EventEmitter();
    channel.write = (line, done) => { records.push(JSON.parse(line)); queueMicrotask(done); };
    let captures = 0, starts = 0, rejectedStarts = 0, failNextStart = false;
    const embedded = createEmbeddedView(channel, { pooled: true });
    t.after(() => embedded.close());
    embedded.start({ ...chrome, async send(...args) {
      if (args[0] === 'Page.captureScreenshot') captures++;
      if (args[0] === 'Page.startScreencast') {
        starts++;
        if (failNextStart) {
          failNextStart = false;
          rejectedStarts++;
          throw new Error('injected transient screencast start failure');
        }
      }
      return chrome.send(...args);
    } }, target);
    const send = (op, fields = {}) => embedded.receive(JSON.stringify({ view: { op, ...fields } }));
    const wait = (check, message) => until(() => records.find(check), message);
    return { records, send, wait, captures: () => captures, starts: () => starts,
      rejectedStarts: () => rejectedStarts, rejectNextStart: () => { failNextStart = true; } };
  }
  const av = view(a, at), bv = view(b, bt);
  for (const v of [av, bv]) v.send('probe', viewport);
  const [ap, bp] = await Promise.all([av, bv].map(v => v.wait(r => r.view, 'missing real Chromium probe')));
  for (const [v, record] of [[av, ap], [bv, bp]]) {
    assert.equal(record.view.jpeg, '');
    assert.ok(Number.isSafeInteger(record.view.pointer_epoch));
    assert.equal(v.captures(), 0);
  }
  for (const [v, target, session, chrome] of [[av, at, as, a], [bv, bt, bs, b], [av, at, as, a]]) {
    assert.deepEqual(await evaluate(chrome, session, '[document.visibilityState,document.hasFocus()]'), ['visible', true]);
    const epoch = (v.records.filter(r => r.view).at(-1)).view.pointer_epoch;
    v.send('agentgrant', { mode: 'control', grant: 'pool', target, origin: new URL(url).origin, epoch });
    const sequence = (v.records.filter(r => r.agent).at(-1)?.agent.sequence ?? 0) + 1;
    v.send('agentrequest', { grant: 'pool', target, origin: new URL(url).origin, sequence, request: { kind: 'dom' } });
    const { agent } = await v.wait(r => r.agent?.sequence === sequence, 'DOM observation never returned');
    assert.ok(agent.result.data?.some(item => item.tag === 'p'), JSON.stringify(agent.result));
    await evaluate(chrome, session, 'document.querySelector("input").focus()');
    const text = String(sequence);
    v.send('key', { target, key: text, modifiers: 0 });
    await until(async () => (await evaluate(chrome, session, 'document.querySelector("input").value')).endsWith(text), 'focused input lost');
  }
  bv.send('new');
  await bv.wait(r => r.viewInvalidated, 'tab selection did not invalidate');
  bv.send('probe', { ...viewport, captureId: 100 });
  const alternate = await bv.wait(r => r.view && r.view.target !== bt, 'alternate tab missing');
  assert.equal(alternate.view.captureId, 100);
  bv.send('select', { target: bt });
  await until(() => bv.records.filter(r => r.viewInvalidated).length >= 2, 'selection restore did not invalidate');
  bv.send('probe', { ...viewport, captureId: 101 });
  await bv.wait(r => r.view?.captureId === 101, 'restored tab probe missing');
  await evaluate(b, bs, 'document.querySelector("input").focus()');
  bv.send('key', { target: bt, key: 'z', modifiers: 0 });
  await until(async () => (await evaluate(b, bs, 'document.querySelector("input").value')).endsWith('z'), 'restored tab lost keyboard');
  assert.equal(await evaluate(a, as, 'document.hasFocus()'), true);

  const captureId = 102;
  av.rejectNextStart();
  av.send('stream', { ...viewport, captureId });
  const first = (await av.wait(r => r.view?.captureId === captureId, 'missing first compositor frame')).view;
  assert.match(first.jpeg, /^\/9j\//);
  assert.equal(first.target, at);
  assert.equal(first.width, viewport.width);
  assert.ok(Number.isSafeInteger(first.pointer_epoch));
  assert.equal(av.rejectedStarts(), 1);
  const casts = av.starts();
  await evaluate(a, as, 'document.title = "title only"');
  await av.wait(r => r.view?.captureId === captureId && r.view.title === 'title only', 'static title did not refresh');
  assert.equal(av.starts(), casts);
  await evaluate(a, as, 'document.body.style.background = "red"');
  await av.wait(r => r.view?.captureId === captureId && r.view.jpeg !== first.jpeg, 'paint did not produce another frame');
  await evaluate(a, as, `window.animation = document.body.animate(
    [{ background: 'red' }, { background: 'blue' }], { duration: 600, iterations: Infinity }); true`);
  const painted = av.records.filter(r => r.view?.captureId === captureId).length;
  av.send('key', { target: at, key: 'q', modifiers: 0 });
  await until(async () => (await evaluate(a, as, 'document.querySelector("input").value')).endsWith('q'), 'animation stream lost keyboard');
  await until(() => av.records.filter(r => r.view?.captureId === captureId).length > painted + 1, 'animation did not stream');
  await evaluate(a, as, 'window.animation.cancel()');
  assert.ok(!bv.records.some(r => r.view?.captureId === captureId));
  av.rejectNextStart();
  await a.send('Page.navigate', { url: url + '?full' }, as);
  await av.wait(r => r.viewInvalidated, 'full same-origin commit did not invalidate');
  await av.wait(r => r.view?.captureId === captureId && r.view.url === url + '?full', 'stream did not rebind after commit');
  assert.equal(av.rejectedStarts(), 2);
  await evaluate(a, as, 'history.pushState({}, "", "?history")');
  await av.wait(r => r.view?.captureId === captureId && r.view.url === url + '?history', 'static history did not refresh');
  av.send('new');
  const alternateTarget = (await av.wait(r => r.view?.captureId === captureId && r.view.target !== at,
    'stream did not follow a new selection')).view.target;
  av.send('select', { target: at });
  await until(() => av.records.filter(r => r.view?.captureId === captureId).at(-1)?.view.target === at, 'stream did not restore selection');
  av.send('close', { target: alternateTarget });
  await until(() => av.records.filter(r => r.view?.captureId === captureId).at(-1)?.view.tabs.length === 1,
    'closing inactive tab did not refresh metadata');
  av.send('unstream');
  await delay(100);
  const count = av.records.filter(r => r.view?.captureId === captureId).length;
  await evaluate(a, as, 'document.body.style.background = "green"');
  await delay(150);
  assert.equal(av.records.filter(r => r.view?.captureId === captureId).length, count);
  assert.equal(av.captures(), 0);
  av.send('frame', { ...viewport, captureId: 103 });
  await av.wait(r => r.view?.captureId === 103 && r.view.jpeg, 'legacy explicit frame did not capture');
  assert.equal(av.captures(), 1);
  const { browserContextId } = await b.send('Target.createBrowserContext');
  const temporary = await b.send('Target.createTarget', { url: 'about:blank', browserContextId });
  await assert.rejects(a.send('Target.attachToTarget', temporary), /outside browser context/);
  await assert.rejects(a.send('Target.disposeBrowserContext', { browserContextId }), /outside browser context/);
  await Promise.all([b.send('Target.disposeBrowserContext', { browserContextId }), b.close()]);
  assert.equal(seenForeign, false);
  assert.equal(await evaluate(a, as, 'document.hasFocus()'), true);
  await a.close();
});

test('pooled capture drops an interrupted JPEG and retries a transient HTTP probe', { timeout: 10000 }, async () => {
  const target = 'A';
  let url = 'https://example.test/';
  const records = [];
  const output = new EventEmitter();
  output.write = (line, done) => { records.push(JSON.parse(line)); queueMicrotask(done); };
  let onEvent, attempts = 0, attaches = 0, captures = 0;
  const stalled = Promise.withResolvers();
  const embedded = createEmbeddedView(output, { pooled: true });
  embedded.start({
    onEvent(listener) { onEvent = listener; },
    async send(method) {
      switch (method) {
        case 'Target.getTargets': return { targetInfos: [{ type: 'page', targetId: target, url, title: 'Page' }] };
        case 'Target.attachToTarget': return { sessionId: String(++attaches) };
        case 'Page.enable': if (++attempts === 1) throw new Error('transient'); break;
        case 'Page.getLayoutMetrics': return { cssVisualViewport: { pageX: 0, pageY: 0 } };
        case 'Page.captureScreenshot': return ++captures === 1 ? stalled.promise : { data: 'fresh' };
      }
      return {};
    },
  }, target);
  const send = (op, captureId) => embedded.receive(JSON.stringify({ view: { op, ...viewport, captureId } }));
  try {
    send('probe', 1);
    await until(() => attempts === 1, 'first probe missing');
    assert.deepEqual(records, []);
    send('probe', 2);
    await until(() => records.some(r => r.view?.captureId === 2 && Number.isSafeInteger(r.view.pointer_epoch)), 'retry missing');
    assert.equal(attaches, 2);
    send('frame', 3);
    await until(() => captures === 1, 'delayed frame did not start');
    url = 'https://example.test/' + 'a'.repeat(2048);
    onEvent('Page.frameNavigated', { frame: { url, id: target } }, '2');
    assert.ok(records.at(-1).viewInvalidated);
    send('probe', 4);
    stalled.resolve({ data: 'stale' });
    const { view } = await until(() => records.find(r => r.view?.captureId === 4), 'redacted probe missing');
    assert.equal(view.url, '');
    assert.equal(view.jpeg, '');
    assert.equal(view.pointer_epoch, undefined);
    assert.ok(!records.some(r => r.view?.captureId === 3));
    send('frame', 5);
    const restored = await until(() => records.find(r => r.view?.captureId === 5), 'redacted visible frame missing');
    assert.equal(restored.view.jpeg, 'fresh');
    assert.equal(restored.view.pointer_epoch, undefined);
  } finally {
    embedded.close();
  }
});

test('trusted pool stdio: local first, two Cloud routes to the same URL, revoke, close and EOF cleanup', { timeout: 30_000 }, async t => {
  const ports = [];
  const requests = [[], [], []];
  for (let i = 0; i < requests.length; ++i) {
    ports.push(await listen(httpServer((req, res) => {
      requests[i].push(req.url);
      assert.equal(req.headers['proxy-authorization'], undefined);
      res.setHeader('Content-Type', req.url === '/worker.js' ? 'text/javascript' : 'text/html');
      if (req.url === '/redirect') return res.writeHead(302, { location: '/redirected' }).end();
      if (req.url === '/worker.js') return res.end("fetch('/worker-hit')");
      res.end(`<title>route-${i}</title><p>route-${i}</p><script>if (location.pathname === '/') new Worker('/worker.js');</script>`);
    }), t));
  }
  const serviceId = 'svc_d136f8af-5785-4fd6-acd0-59614da76c7f';
  const boot = {};
  const url = `http://127.0.0.1:${ports[0]}/`;
  for (const i of [1, 2]) {
    const token = String(i).repeat(64);
    const sockets = new Set();
    const bridge = createServer(socket => {
      sockets.add(socket);
      socket.once('close', () => sockets.delete(socket));
      socket.on('error', () => {});
      let pending = '';
      function header(chunk) {
        pending += chunk.toString();
        if (!pending.endsWith('\n')) return;
        socket.off('data', header);
        assert.deepEqual(JSON.parse(pending), { token, serviceId });
        const upstream = createConnection(ports[i], '127.0.0.1', () => {
          socket.write(Buffer.from([1]));
          socket.pipe(upstream).pipe(socket);
        });
        upstream.on('error', () => socket.destroy());
        socket.once('close', () => upstream.destroy());
      }
      socket.on('data', header);
    });
    const bridgePort = await listen(bridge, t);
    t.after(() => { for (const socket of sockets) socket.destroy(); });
    boot[i] = { bridgePort, token, url, services: [{ serviceId, protocol: 'tcp', port: ports[0] }] };
  }
  const root = await mkdtemp(join(tmpdir(), 'ddg-pool-test-'));
  const child = spawn(process.execPath, [new URL('./service-browser.mjs', import.meta.url).pathname], {
    env: { ...process.env, HOME: root, TMPDIR: root, DDG_BROWSER_EMBEDDED: '1', DDG_BROWSER_POOL: '1' },
    stdio: ['pipe', 'pipe', 'pipe'],
  });
  const exited = once(child, 'close');
  // Clean processes before any server hooks wait for active browser connections.
  async function cleanup() {
    child.stdin.end();
    const result = await Promise.race([exited, delay(3000, false, { ref: false })]);
    if (!result) { child.kill('SIGKILL'); await exited; }
    await rm(root, { recursive: true, force: true });
  }
  const records = [];
  let stderr = '';
  child.stderr.setEncoding('utf8').on('data', chunk => { stderr += chunk; });
  createInterface({ input: child.stdout }).on('line', line => {
    const frame = /^([1-9][0-9]{0,19})\t([DCE])\t(.*)$/.exec(line);
    assert.ok(frame, 'pool stdout contained a non-protocol line');
    const [, id, op, payload] = frame;
    if (op === 'C') assert.equal(payload, '');
    records.push({ id, op, ...(op === 'D' ? JSON.parse(payload) : { code: payload }) });
  });
  const send = (id, op, data) => child.stdin.write(`${id}\t${op}\t${data === undefined ? '' : JSON.stringify(data)}\n`);
  const control = (id, op, fields = {}) => send(id, 'D', { view: { op, ...fields } });
  const probe = (id, check) => until(() => {
    assert.equal(child.exitCode, null, stderr);
    assert.ok(!records.some(r => r.id === id && r.op === 'E'), `${id} failed`);
    const view = records.filter(r => r.id === id && r.view).at(-1)?.view;
    if (view && check(view)) return view;
    control(id, 'probe', viewport);
  }, `no matching probe for ${id}: ${JSON.stringify(records.slice(-12))}`);
  const local = '99999999999999999999', cloudA = '4', cloudB = '2';
  try {
    child.stdin.write('5\tO\t{"remote":false,"remote":true}\n');
    send('6', 'O', { remote: false, extra: null });
    send('7', 'O', { remote: 'false' });
    await until(() => ['5', '6', '7'].every(id => records.some(r => r.id === id && r.op === 'E' &&
      r.code === 'INVALID_BOOTSTRAP')), 'invalid open accepted');
    send(local, 'O', { remote: false });
    control(local, 'initialnavigate', { url });
    const localView = await probe(local, v => v.title === 'route-0');
    assert.equal(localView.annotation_revision, undefined, 'background probes must not establish annotation scope');
    const painted = await until(() => {
      const view = records.find(r => r.id === local && r.view?.annotation_revision)?.view;
      if (view) return view;
      control(local, 'frame', { ...viewport, captureId: 77 });
    }, 'no visible local frame for annotation');
    const { target, annotation_revision: revision } = painted;
    control(local, 'annotationhit', { target, revision, id: 1, x: 12, y: 24, pin: 1 });
    const hit = await until(() => records.find(r => r.id === local && r.annotation?.id === 1)?.annotation, 'missing local annotation hit');
    assert.equal(hit.hit?.tag, 'p');
    control(local, 'annotationcapture', { target, revision, id: 2, pins: [1] });
    const captured = await until(() => records.find(r => r.id === local && r.annotation?.id === 2)?.annotation, 'missing annotation capture');
    assert.equal(captured.capture?.url, url);
    for (const [id, i] of [[cloudA, 1], [cloudB, 2]]) {
      send(id, 'O', { remote: true });
      send(id, 'D', boot[i]);
    }
    const [a, b] = await Promise.all([probe(cloudA, v => v.title === 'route-1'), probe(cloudB, v => v.title === 'route-2')]);
    assert.deepEqual([localView, a, b].map(v => v.url), [url, url, url]);
    control(cloudA, 'annotationhit', { target: a.target, revision, id: 3, x: 12, y: 24, pin: 1 });
    assert.ok(!records.some(r => r.id !== local && r.annotation));
    assert.deepEqual([localView, a, b].map(v => v.tabs.length), [1, 1, 1]);
    assert.equal(new Set([localView, a, b].map(v => v.target)).size, 3);
    await until(() => requests.every(hits => hits.includes('/worker-hit')), () => `worker fetch routing: ${JSON.stringify(requests)}`);
    assert.equal((await readdir(root)).filter(name => name.startsWith('ddg-chrome-')).length, 1);
    control(cloudA, 'navigate', { target: a.target, url: url + 'redirect' });
    await probe(cloudA, v => v.url === url + 'redirected');
    send(cloudA, 'D', { revoke: serviceId });
    control(cloudA, 'navigate', { target: a.target, url: url + 'revoked' });
    control(cloudB, 'navigate', { target: b.target, url: url + 'still-approved' });
    await probe(cloudB, v => v.url === url + 'still-approved');
    control(local, 'navigate', { target: localView.target, url: url + 'still-direct' });
    await probe(local, v => v.url === url + 'still-direct');
    assert.ok(requests.every(hits => !hits.includes('/revoked')));
    assert.ok(requests[1].includes('/redirected'));
    assert.deepEqual(requests.map(hits => [hits.includes('/still-approved'), hits.includes('/still-direct')]),
      [[false, true], [false, false], [true, false]]);
    send(cloudA, 'C');
    await until(() => records.some(r => r.id === cloudA && r.op === 'C'), 'missing Cloud close acknowledgement');
    // Retired traffic cannot resurrect that channel or stop siblings.
    control(cloudA, 'frame', viewport);
    control(local, 'frame', viewport);
    await until(() => records.some(r => r.id === local && r.view?.jpeg), 'local child did not survive Cloud close');
    child.stdin.end();
    assert.deepEqual(await exited, [0, null], stderr);
    assert.equal(stderr, '');
    assert.equal((await readdir(root)).filter(name => name.startsWith('ddg-chrome-')).length, 0);
  } finally {
    await cleanup();
  }
});
