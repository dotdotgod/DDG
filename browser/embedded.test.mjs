import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { randomBytes, randomUUID } from 'node:crypto';
import { once } from 'node:events';
import { mkdtemp, readdir, rm } from 'node:fs/promises';
import { createServer as httpServer } from 'node:http';
import { createConnection, createServer } from 'node:net';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { createInterface } from 'node:readline';
import test from 'node:test';
import { setTimeout as delay } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';
import { Writable } from 'node:stream';
import { createEmbeddedView } from './embedded.mjs';

async function listen(t, server) {
  const sockets = new Set();
  server.on('connection', socket => {
    sockets.add(socket);
    socket.once('close', () => sockets.delete(socket));
  });
  t.after(() => new Promise(resolve => {
    server.close(resolve);
    for (const socket of sockets) socket.destroy();
  }));
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  return server.address().port;
}

async function childBrowser(t, entry) {
  const home = await mkdtemp(join(tmpdir(), 'ddg-embedded-test-'));
  const child = spawn(process.execPath, [fileURLToPath(new URL(entry, import.meta.url))], {
    env: { PATH: process.env.PATH, HOME: home, TMPDIR: home, DDG_BROWSER_EMBEDDED: '1' },
    stdio: ['pipe', 'pipe', 'inherit'],
  });
  child.stdin.on('error', () => {});
  const exit = once(child, 'exit');
  t.after(async () => {
    child.stdin.end();
    const timer = setTimeout(() => child.kill('SIGKILL'), 5000);
    try {
      assert.deepEqual(await exit, [0, null]);
      assert.ok(!(await readdir(home)).some(name => name.startsWith('ddg-chrome-')));
    } finally {
      clearTimeout(timer);
      await rm(home, { recursive: true, force: true });
    }
  });
  let pending;
  let requests = 0, frames = 0;
  const pointer = [];
  const agent = [];
  const annotations = new Map();
  createInterface({ input: child.stdout }).on('line', line => {
    const record = JSON.parse(line);
    if (record.pointer) {
      pointer.push(record.pointer);
      return;
    }
    if (record.agent) {
      agent.push(record.agent);
      return;
    }
    if (record.annotation) {
      annotations.get(record.annotation.id)?.resolve(record.annotation);
      return;
    }
    assert.ok(record.view, 'Unexpected browser event');
    frames++;
    pending?.resolve(record.view);
  });
  const send = record => child.stdin.write(JSON.stringify(record) + '\n');
  const op = (op, params) => send({ view: { op, ...params } });
  async function frame(width = 640, height = 480) {
    pending = Promise.withResolvers();
    requests++;
    op('frame', { width, height });
    const timer = setTimeout(() => pending.reject(new Error(`No view frame for request ${requests} (${width}x${height})`)), 5000);
    try {
      const view = await Promise.race([pending.promise, exit.then(value => assert.fail(`Child exited: ${value}`))]);
      assert.deepEqual(Object.keys(view).filter(key => key !== 'pointer_epoch' && key !== 'annotation_revision').sort(),
        ['height', 'jpeg', 'tabs', 'target', 'title', 'url', 'width']);
      assert.equal(frames, requests);
      assert.equal(view.width, width);
      assert.equal(view.height, height);
      assert.match(view.target, /^[a-f0-9]{1,64}$/i);
      assert.ok(view.tabs.length <= 12 && view.tabs.some(tab => tab.target === view.target));
      assert.ok(view.jpeg.length <= 4 * 1024 * 1024);
      const jpeg = Buffer.from(view.jpeg, 'base64');
      assert.equal(jpeg.readUInt16BE(0), 0xffd8);
      for (let i = 2; i < jpeg.length;) {
        const marker = jpeg.readUInt16BE(i);
        if (marker === 0xffc0 || marker === 0xffc2) {
          assert.deepEqual([jpeg.readUInt16BE(i + 7), jpeg.readUInt16BE(i + 5)], [width, height]);
          return view;
        }
        if (marker === 0xffda) break;
        i += 2 + jpeg.readUInt16BE(i + 2);
      }
      assert.fail('No JPEG size marker');
    } finally {
      clearTimeout(timer);
      pending = undefined;
    }
  }
  async function until(check) {
    for (let i = 0; i < 30; i++) {
      const view = await frame();
      if (check(view)) return view;
      await delay(100);
    }
    assert.fail('Expected view state was not shown');
  }
  const key = (target, key, modifiers = 0) => op('key', { target, key, modifiers });
  const click = (target, x, y) => op('click', { target, x, y });
  let requestId = 0;
  async function annotate(opName, params) {
    const id = ++requestId;
    const request = Promise.withResolvers();
    annotations.set(id, request);
    op(opName, { id, ...params });
    const timer = setTimeout(() => request.reject(new Error('No annotation reply')), 5000);
    try { return await request.promise; }
    finally { clearTimeout(timer); annotations.delete(id); }
  }
  return { send, op, frame, until, key, click, pointer, agent, annotate, frames: () => frames };
}

test('local initial URL works before any frame; annotated pixels stay on the native pipe', { timeout: 25_000 }, async t => {
  const startLoaded = Promise.withResolvers();
  const server = httpServer((req, res) => {
    if (req.url.startsWith('/annotate')) startLoaded.resolve();
    res.setHeader('Content-Type', 'text/html');
    const body = req.url.startsWith('/private') ? `
      <input type="password" value="private" style="position:absolute;left:200px;top:10px">
      <iframe srcdoc="<p>Frame text</p>" style="position:absolute;left:200px;top:50px"></iframe>
      <aside data-private style="position:absolute;left:200px;top:220px">Private metadata</aside>` : '';
    res.end(`<title>annotation</title><style>#item { position:absolute; left:2vw; top:10px; width:25vw; height:30px; margin:0; }</style><main><p id="item" class="sample" data-component="Heading" data-source="ui/Heading.tsx" data-secret-value="never-include">Visible text</p>${body}<form><input type="hidden" value="not rendered"><button>Benign control</button></form></main>`);
  });
  const port = await listen(t, server);
  const root = `http://127.0.0.1:${port}`;
  const local = await childBrowser(t, './local-browser.mjs');
  local.op('initialnavigate', { url: `${root}/annotate?key=private` });
  local.op('initialnavigate', { url: `${root}/ignored` });
  await startLoaded.promise;
  const { target, annotation_revision: revision } = await local.until(v => v.url.startsWith(`${root}/annotate`) && v.annotation_revision);
  const hover = await local.annotate('annotationhit', { target, revision, x: 20, y: 24, pin: 0 });
  assert.equal(hover.hit?.id, 'item');
  assert.deepEqual((await local.annotate('annotationreflow', { target, revision, pins: [1], hits: [hover.id] })).reflow, [null]);
  const hit = await local.annotate('annotationhit', { target, revision, x: 20, y: 24, pin: 1 });
  assert.equal(hit.hit?.tag, 'p');
  assert.equal(hit.hit?.html, '<p id="item" class="sample"></p>');
  assert.equal(hit.hit?.component, 'Heading');
  assert.equal(hit.hit?.source, 'ui/Heading.tsx');
  assert.ok(!JSON.stringify(hit).includes('never-include'));
  const { capture } = await local.annotate('annotationcapture', { target, revision: hit.revision, pins: [1] });
  assert.equal(capture?.url, `${root}/annotate`);
  assert.deepEqual(capture?.viewport, [640, 480]);
  assert.equal(capture?.marks[0].id, 'item');
  assert.equal(Buffer.from(capture.png, 'base64').subarray(0, 8).toString('hex'), '89504e470d0a1a0a');
  const resized = await local.frame(400, 350);
  assert.equal(resized.annotation_revision, hit.revision);
  const reflow = await local.annotate('annotationreflow', { target, revision, pins: [1], hits: [hit.id] });
  assert.deepEqual(reflow.reflow, [[8, 10, 100, 30]]);
  assert.deepEqual((await local.annotate('annotationreflow', {
    target, revision, pins: [1], hits: [hit.id + 100],
  })).reflow, [null]);
  local.op('navigate', { target, url: `${root}/private` });
  const changed = await local.until(v => v.url === `${root}/private` && v.annotation_revision);
  assert.equal((await local.annotate('annotationcheck', { target, revision: hit.revision })).revision, undefined);
  assert.equal((await local.annotate('annotationreflow', {
    target, revision: changed.annotation_revision, pins: [1], hits: [hit.id],
  })).reflow, undefined);
  assert.equal((await local.annotate('annotationhit', { target, revision, x: 12, y: 24, pin: 1 })).hit, undefined);
  const scope = { target, revision: changed.annotation_revision };
  for (const y of [20, 70, 228]) {
    assert.equal((await local.annotate('annotationhit', { ...scope, x: 210, y, pin: 1 })).hit, undefined);
  }
  const fresh = await local.annotate('annotationhit', { ...scope, x: 20, y: 24, pin: 1 });
  assert.equal(fresh.hit?.id, 'item');
  const reviewed = await local.annotate('annotationcapture', { ...scope, pins: [1] });
  assert.ok(reviewed.capture?.png);
  assert.deepEqual(reviewed.capture.marks.map(mark => mark.id), ['item']);
  assert.equal((await local.annotate('annotationcheck', scope)).revision, scope.revision);
});

test('standalone local annotation capture crops offscreen pins without moving the page', { timeout: 20_000 }, async t => {
  const server = httpServer((_req, res) => {
    res.setHeader('Content-Type', 'text/html');
    res.end(`<!doctype html><title>Marks</title>
      <style>body { height:2000px } section { position:absolute;left:20px;width:80px;height:40px;background:#c00 }</style>
      <section id="first" style="top:100px"></section>
      <section id="second" style="top:1000px"></section>
      <button style="position:fixed;left:200px;top:10px;width:100px;height:40px"
        onclick="window.scrollTo(0,900)">Scroll</button>
      <script>addEventListener('scroll', () => { if (scrollY === 900) document.title = 'Down' })</script>`);
  });
  const port = await listen(t, server);
  const local = await childBrowser(t, './local-browser.mjs');
  local.op('initialnavigate', { url: `http://127.0.0.1:${port}/` });
  const first = await local.until(v => v.title === 'Marks' && v.annotation_revision);
  const { target, annotation_revision: revision } = first;
  const scope = { target, revision };
  assert.equal((await local.annotate('annotationhit', { ...scope, x: 35, y: 115, pin: 2 })).hit.id, 'first');
  local.click(target, 220, 25);
  await local.until(v => v.title === 'Down' && v.annotation_revision === revision);
  assert.equal((await local.annotate('annotationhit', { ...scope, x: 35, y: 115, pin: 8 })).hit.id, 'second');
  const send = () => local.annotate('annotationcapture', { ...scope, pins: [2, 8] });
  const { capture } = await send();
  assert.deepEqual(capture.scroll, [0, 900]);
  assert.deepEqual(capture.marks.map(mark => mark.bounds), [[20, -800, 80, 40], [20, 100, 80, 40]]);
  const crop = Buffer.from(capture.crops[0], 'base64');
  assert.deepEqual([crop.readUInt32BE(16), crop.readUInt32BE(20)], [80, 40]);
  assert.equal(capture.crops[1], null);
  assert.equal((await send()).capture.scroll[1], 900);
});

test('non-CEF embedded channels never run live annotation controls', async t => {
  for (const local of [false, true]) {
    const output = new Writable({ write() { assert.fail('Unexpected live annotation output'); } });
    const embedded = createEmbeddedView(output, { pooled: true, local });
    t.after(() => { embedded.close(); output.destroy(); });
    const calls = [];
    embedded.start({ onEvent() {}, async send(method) { calls.push(method); } }, 'page');
    for (const view of [
      { op: 'annotationlive', width: 640, height: 480, captureId: 1 },
      { op: 'annotationoverlay', pins: [], hits: [], active: true },
    ]) assert.equal(embedded.receive(JSON.stringify({ view })), true);
    await embedded.activate('page');
    assert.deepEqual(calls, []);
  }
});

test('remote embedded channels ignore startup navigation and annotation operations', async t => {
  const output = new Writable({ write(_chunk, _encoding, done) { assert.fail('Remote annotation output'); done(); } });
  const embedded = createEmbeddedView(output, { pooled: true });
  t.after(() => { embedded.close(); output.destroy(); });
  embedded.start({ onEvent() {}, async send(method) { assert.fail(`Remote CDP call: ${method}`); } }, 'page');
  for (const view of [
    { op: 'initialnavigate', url: 'https://example.test/' },
    { op: 'annotationhit', target: 'page', id: 1, revision: 1, x: 1, y: 1, pin: 1 },
    { op: 'annotationcapture', target: 'page', id: 2, revision: 1, pins: [1] },
    { op: 'annotationcheck', target: 'page', id: 3, revision: 1 },
    { op: 'annotationreflow', target: 'page', id: 4, revision: 1, pins: [1], hits: [1] },
  ]) embedded.receive(JSON.stringify({ view }));
  await embedded.activate('not-a-tab');
});

test('Host rejects a frame without navigation events and does not acknowledge input', async t => {
  const output = new Writable({ write() { assert.fail('Unexpected Host notification'); } });
  const embedded = createEmbeddedView(output, { pooled: true, host: true });
  t.after(() => { embedded.close(); output.destroy(); });
  const calls = [];
  embedded.start({ onEvent() {}, async send(method) {
    calls.push(method);
    if (method === 'Target.getTargets') return { targetInfos: [{ type: 'page', targetId: 'page', url: 'about:blank', title: '' }] };
    if (method === 'Target.attachToTarget') return { sessionId: 'session' };
    if (method === 'Page.enable') throw new Error('Page events unavailable');
    return {};
  } }, 'page');
  await assert.rejects(embedded.request({ op: 'probe', width: 640, height: 480 }));
  await assert.rejects(embedded.request({ op: 'text', target: 'page', text: 'must not type' }));
  assert.deepEqual(calls, ['Target.getTargets', 'Target.attachToTarget', 'Emulation.setFocusEmulationEnabled',
    'Page.enable', 'Target.detachFromTarget']);
});

test('Host awaits a screencast start, rejects failed binds, and fences old sessions and geometry', { timeout: 5000 }, async t => {
  const frames = [];
  const output = new Writable({ write(chunk, _encoding, done) { frames.push(JSON.parse(chunk).stream); done(); } });
  const embedded = createEmbeddedView(output, { pooled: true, host: true });
  t.after(() => { embedded.close(); output.destroy(); });
  const gate = Promise.withResolvers();
  let entered = Promise.withResolvers();
  const detached = [], acked = [];
  let onEvent, attaches = 0, attempts = 0;
  let frame = { id: 'frame', loaderId: 'loader1', url: 'https://example.test/' };
  embedded.start({ onEvent(listener) { onEvent = listener; }, async send(method, params, sessionId) {
    switch (method) {
      case 'Target.getTargets': return { targetInfos: [{ targetId: 'page', type: 'page', url: frame.url, title: 'Test' }] };
      case 'Target.attachToTarget': return { sessionId: `s${++attaches}` };
      case 'Target.detachFromTarget': detached.push(params.sessionId); break;
      case 'Page.getFrameTree': return { frameTree: { frame } };
      case 'Page.startScreencast':
        entered.resolve(sessionId);
        if (++attempts === 1) await gate.promise;
        break;
      case 'Page.screencastFrameAck': acked.push([sessionId, params.sessionId]); break;
      case 'Page.captureScreenshot': assert.fail('Screencast used captureScreenshot');
    }
    return {};
  } }, 'page');
  const start = (captureId, width) => embedded.request({ op: 'stream', width, height: 240, captureId });
  const jpeg = (label, width) => {
    const header = Buffer.from('ffd8ffc000080800f0000001', 'hex');
    header.writeUInt16BE(width, 9);
    return Buffer.concat([header, Buffer.from(label)]).toString('base64');
  };
  const screencast = (session, label, width, raster = width) => onEvent('Page.screencastFrame', {
    data: jpeg(label, raster), sessionId: 1, metadata: { deviceWidth: width, deviceHeight: 240 },
  }, session);
  let settled = false;
  const rejected = assert.rejects(start(1, 320).finally(() => { settled = true; }));
  assert.equal(await entered.promise, 's2');
  assert.equal(settled, false);
  gate.reject(new Error('CDP rejected the start'));
  await rejected;
  assert.deepEqual(detached, ['s2']);

  await start(2, 320);
  screencast('s3', 'first', 320);
  while (!frames.length) await delay(10);
  const alias = frames[0].target;
  await start(3, 400);
  screencast('s3', 'old-resize', 320);
  screencast('s4', 'wrong-size', 320);
  screencast('s4', 'transition-wrong-aspect', 400, 320);
  screencast('s4', 'resized', 400);
  while (frames.length < 2) await delay(10);
  assert.equal(frames[1].target, alias);
  entered = Promise.withResolvers();
  frame = { ...frame, loaderId: 'loader2', url: 'https://example.test/new' };
  onEvent('Page.frameNavigated', { frame }, 's1');
  screencast('s4', 'old-commit', 400);
  assert.equal(await entered.promise, 's5');
  screencast('s4', 'late-commit', 400);
  screencast('s5', 'current', 400);
  while (frames.length < 3) await delay(10);
  assert.deepEqual(frames.map(({ captureId, jpeg }) => [captureId, jpeg]),
    [[2, jpeg('first', 320)], [3, jpeg('resized', 400)], [3, jpeg('current', 400)]]);
  assert.notEqual(frames[2].target, alias);
  assert.deepEqual(acked.map(([session]) => session), ['s3', 's4', 's4', 's4', 's4', 's5']);
  await embedded.request({ op: 'unstream' });
  assert.deepEqual(detached, ['s2', 's3', 's4', 's5']);
});

test('Local stream withholds its epoch while loading and rebinds after a fragment', { timeout: 5000 }, async t => {
  const records = [];
  const output = new Writable({ write(chunk, _encoding, done) { records.push(JSON.parse(chunk)); done(); } });
  const embedded = createEmbeddedView(output, { pooled: true, local: true });
  t.after(() => { embedded.close(); output.destroy(); });
  let started = Promise.withResolvers();
  let emit, session = 0;
  const origin = 'https://example.test';
  const frame = { id: 'top', loaderId: 'blank', url: 'about:blank' };
  embedded.start({ onEvent(listener) { emit = listener; }, async send(method, _, sessionId) {
    if (method === 'Target.getTargets') return { targetInfos: [{ targetId: 'page', type: 'page', url: frame.url + (frame.urlFragment ?? '') }] };
    if (method === 'Target.attachToTarget') return { sessionId: `s${++session}` };
    if (method === 'Page.getFrameTree') return { frameTree: { frame } };
    if (method === 'Page.startScreencast') started.resolve(sessionId);
    return {};
  } }, 'page');
  const send = (op, body) => embedded.receive(JSON.stringify({ view: { op, ...body } }));
  const views = () => records.flatMap(r => r.view ? [r.view] : []);
  const paint = async (sessionId, index) => {
    const data = Buffer.from('ffd8ffc000080800f0014001', 'hex').toString('base64');
    emit('Page.screencastFrame', { data, sessionId: index, metadata: { deviceWidth: 320, deviceHeight: 240 } }, sessionId);
    while (views().length < index) await delay(5);
    return views().at(-1);
  };
  send('stream', { width: 320, height: 240, captureId: 17 });
  await paint(await started.promise, 1);
  started = Promise.withResolvers();
  Object.assign(frame, { loaderId: 'web', url: `${origin}/` });
  emit('Page.frameNavigated', { frame }, 's1');
  const loadedSession = await started.promise;
  assert.equal((await paint(loadedSession, 2)).pointer_epoch, undefined);
  emit('Page.frameStoppedLoading', { frameId: frame.id }, 's1');
  const { pointer_epoch: epoch } = await paint(loadedSession, 3);
  assert.ok(Number.isSafeInteger(epoch));
  send('agentgrant', { target: 'page', origin, epoch, grant: 'old', mode: 'control' });
  started = Promise.withResolvers();
  frame.urlFragment = '#next';
  emit('Page.navigatedWithinDocument', { frameId: frame.id }, 's1');
  assert.ok(records.some(r => r.pointer?.grant === 'old'));
  const fresh = await paint(await started.promise, 4);
  assert.equal(fresh.captureId, 17);
  assert.equal(fresh.url, `${origin}/#next`);
  assert.notEqual(fresh.pointer_epoch, epoch);
  send('agentgrant', { target: 'page', origin, epoch, grant: 'stale', mode: 'control' });
  assert.ok(records.some(r => r.pointer?.grant === 'stale'));
});

async function stalledPooledInput(t) {
  const commands = [], overflows = [], frames = [];
  const entered = Promise.withResolvers(), stalled = Promise.withResolvers();
  const target = 'page', origin = 'https://input.example';
  const output = new Writable({ write(chunk, _encoding, done) { frames.push(JSON.parse(chunk)); done(); } });
  const embedded = createEmbeddedView(output, { pooled: true, onOverflow: () => overflows.push(true) });
  t.after(() => { embedded.close(); stalled.resolve(); output.destroy(); });
  let event;
  embedded.start({ onEvent(handler) { event = handler; }, async send(method, params) {
    switch (method) {
      case 'Target.getTargets': return { targetInfos: [{ targetId: target, type: 'page', url: origin, title: '' }] };
      case 'Target.attachToTarget': return { sessionId: 'session' };
      case 'Page.getLayoutMetrics': return { cssVisualViewport: { pageX: 0, pageY: 0 } };
      case 'Page.captureScreenshot': commands.push(['capture']); return { data: 'jpeg' };
      case 'Input.dispatchMouseEvent': {
        const { type, x, deltaX, deltaY } = params;
        commands.push(type === 'mouseWheel' ? [type, x, deltaX, deltaY] : [type, x]);
        if (commands.length === 1) { entered.resolve(); await stalled.promise; }
        return {};
      }
      case 'Input.dispatchKeyEvent': commands.push([params.type]); return {};
      default: return {};
    }
  } }, target);
  const send = (op, params) => assert.equal(embedded.receive(JSON.stringify({ view: { op, ...params } })), true);
  const capture = () => send('frame', { width: 640, height: 480 });
  const move = x => send('move', { target, x, y: 10 });
  const wheel = (x, dx, dy) => send('wheel', { target, x, y: 10, dx, dy });
  const click = x => send('click', { target, x, y: 10 });
  const key = () => send('key', { target, key: 'Enter', modifiers: 0 });
  const drain = () => embedded.activate('missing');
  capture();
  await drain();
  const grant = { target, origin, grant: 'test-grant' };
  const allow = () => send('agentgrant', { ...grant, epoch: frames[0].view.pointer_epoch });
  commands.length = 0;
  wheel(1, 10, 20);
  await entered.promise;
  return { commands, overflows, send, capture, move, wheel, click, key, allow, grant, drain,
    release: stalled.resolve, navigate: () => event('Page.frameNavigated', { frame: { id: 'top', url: origin } }, 'session') };
}

test('pooled receive coalesces only pending adjacent motion with the same context', async t => {
  const { commands, overflows, send, capture, move, wheel, click, key, allow, release, drain } = await stalledPooledInput(t);
  wheel(1, 1, 2); // Same point as the in-flight wheel; must queue separately.
  for (let x = 1; x <= 200; x++) move(x);
  click(201);
  for (let i = 0; i < 200; i++) wheel(1, 1, -2);
  wheel(2, 5, 6);
  wheel(2, 1, 2);
  wheel(3, Number.MAX_VALUE, 1);
  wheel(3, Number.MAX_VALUE, 1);
  wheel(3, Infinity, 500); // Invalid delta must not contaminate the valid wheel.
  key();
  move(202);
  allow();
  move(203);
  send('agentstop');
  move(204);
  send('unstream');
  move(205);
  capture();
  move(206);
  assert.deepEqual(commands, [['mouseWheel', 1, 10, 20]], 'The in-flight wheel must remain unchanged');
  release();
  await drain();
  assert.deepEqual(overflows, []);
  assert.deepEqual(commands, [
    ['mouseWheel', 1, 10, 20], ['mouseWheel', 1, 1, 2], ['mouseMoved', 200], ['mousePressed', 201], ['mouseReleased', 201],
    ['mouseWheel', 1, 200, -400], ['mouseWheel', 2, 6, 8],
    ['mouseWheel', 3, Number.MAX_VALUE, 1], ['mouseWheel', 3, Number.MAX_VALUE, 1],
    ['keyDown'], ['keyUp'], ['mouseMoved', 202], ['mouseMoved', 203], ['mouseMoved', 204],
    ['mouseMoved', 205], ['capture'], ['mouseMoved', 206],
  ]);
});

test('pooled wheel reversals stay ordered on each axis', async t => {
  const { commands, wheel, release, drain } = await stalledPooledInput(t);
  wheel(2, 0, -100); // At scrollTop=0 this cannot scroll up, but the next event can scroll down.
  wheel(2, 0, 100);
  wheel(3, 100, 4);
  wheel(3, -100, 5);
  wheel(4, 0, 5);
  wheel(4, 2, 0);
  release();
  await drain();
  assert.deepEqual(commands.slice(1), [
    ['mouseWheel', 2, 0, -100], ['mouseWheel', 2, 0, 100],
    ['mouseWheel', 3, 100, 4], ['mouseWheel', 3, -100, 5],
    ['mouseWheel', 4, 2, 5],
  ]);
});

for (const mixed of [false, true]) {
  test(`${mixed ? 'mixed motion' : 'varying wheel'} flood leaves room for discrete input`, async t => {
    const { commands, overflows, move, wheel, click, key, release, drain } = await stalledPooledInput(t);
    const expected = [];
    for (let x = 2; x < 402; x++) {
      if (mixed && x % 2) {
        move(x);
        expected.push(['mouseMoved', x]);
      } else {
        wheel(x, 1, 2);
        expected.push(['mouseWheel', x, 1, 2]);
      }
    }
    click(500);
    key();
    release();
    await drain();
    assert.deepEqual(overflows, []);
    assert.deepEqual(commands.slice(-4), [['mousePressed', 500], ['mouseReleased', 500], ['keyDown'], ['keyUp']]);
    const motion = commands.slice(1, -4);
    assert.ok(motion.length > 1 && motion.length < 127);
    assert.deepEqual(motion, expected.slice(0, motion.length));
    move(501);
    await drain();
    assert.deepEqual(commands.at(-1), ['mouseMoved', 501]);
  });
}

test('queued pooled motion does not survive a document commit', async t => {
  const { commands, move, wheel, navigate, capture, release, drain } = await stalledPooledInput(t);
  move(2);
  wheel(3, 4, 5);
  navigate();
  capture();
  release();
  await drain();
  assert.deepEqual(commands, [['mouseWheel', 1, 10, 20], ['capture']]);
});

for (const op of ['click', 'agentmove']) {
  test(`pooled ${op} still overflows at 128 outstanding commands`, async t => {
    const { overflows, send, allow, grant, click, release } = await stalledPooledInput(t);
    allow();
    const action = sequence => op === 'click' ? click(3) : send(op, { ...grant, sequence, x: 3, y: 10 });
    for (let i = 1; i < 128; i++) action(i);
    assert.deepEqual(overflows, []);
    action(128);
    assert.deepEqual(overflows, [true]);
    release();
  });
}

test('capture failures log only a rate-limited fixed code and leave the next frame retryable', async t => {
  const logged = t.mock.method(console, 'error', () => {});
  const frames = [];
  const output = new Writable({ write(chunk, _encoding, done) { frames.push(JSON.parse(chunk)); done(); } });
  const embedded = createEmbeddedView(output, { pooled: true });
  t.after(() => { embedded.close(); output.destroy(); });
  let attempts = 0;
  embedded.start({ onEvent() {}, async send(method) {
    switch (method) {
      case 'Target.getTargets': return { targetInfos: [{ targetId: 'page', type: 'page', url: 'about:blank', title: '' }] };
      case 'Target.attachToTarget': return { sessionId: 'session' };
      case 'Page.getLayoutMetrics': return { cssVisualViewport: { pageX: 0, pageY: 0 } };
      case 'Page.captureScreenshot':
        if (++attempts < 3) throw new Error('https://private/?token=secret');
        return { data: 'fresh' };
    }
    return {};
  } }, 'page');
  for (const captureId of [1, 2, 3]) {
    embedded.receive(JSON.stringify({ view: { op: 'frame', width: 320, height: 240, captureId } }));
    await embedded.activate('page');
  }
  assert.deepEqual(logged.mock.calls.map(call => call.arguments), [['CAPTURE_FAILED']]);
  assert.deepEqual(frames.map(({ view }) => [view.captureId, view.jpeg]), [[3, 'fresh']]);
});

test('embedded frame bounds and JPEG quality are enforced before output', async t => {
  const screenshots = [];
  const output = new Writable({ write(_chunk, _encoding, done) { done(); } });
  const embedded = createEmbeddedView(output);
  t.after(() => { embedded.close(); output.destroy(); });
  embedded.start({ onEvent() {}, async send(method, params) {
    switch (method) {
      case 'Target.getTargets': return { targetInfos: [{ targetId: 'page', type: 'page', url: 'about:blank', title: '' }] };
      case 'Target.attachToTarget': return { sessionId: 'session' };
      case 'Emulation.setDeviceMetricsOverride': return {};
      case 'Page.getLayoutMetrics': return { cssVisualViewport: { pageX: 0, pageY: 0 } };
      case 'Page.captureScreenshot':
        screenshots.push([params.clip.width, params.clip.height, params.clip.scale, params.quality]);
        return { data: '/9j/2Q==' };
    }
  } }, 'page');
  for (const [width, height, scale, quality] of [
    [32, 32, 1, 70], [1600, 1000, 1, 70], [1600, 1001, 1, 60],
    [2560, 810, 1, 60], [810, 2560, 1, 60], [1920, 1080, 1, 60],
    [3840, 2160, 0.5, 60], [8192, 2048, 0.3125, 60], [2048, 8192, 0.3125, 60],
    [31, 32], [32, 31], [8193, 32], [32, 8193], [8192, 2049], [320, 200.5],
  ]) {
    embedded.receive(JSON.stringify({ view: { op: 'frame', width, height } }));
    await embedded.activate('page'); // Drain the serial queue without changing the active tab.
    assert.deepEqual(screenshots.splice(0), quality === undefined ? [] : [[width, height, scale, quality]], `${width}x${height}`);
  }
});

test('agent pointer requires the displayed selection, viewport, and live HTTP origin', async t => {
  const origin = 'https://app.example:8443';
  const page = (targetId, url) => ({ targetId, type: 'page', url, title: '' });
  const pages = [page('page', `${origin}/`)];
  const mouse = [], pointer = [], views = [];
  let listener, captureWait, captureStarted, navigateOnPress = false;
  const output = new Writable({ write(chunk, _encoding, done) {
    const record = JSON.parse(chunk);
    if (record.view) views.push(record.view);
    if (record.pointer) pointer.push(record.pointer);
    done();
  } });
  const embedded = createEmbeddedView(output);
  t.after(() => { embedded.close(); output.destroy(); });
  embedded.start({ onEvent(onEvent) { listener = onEvent; }, async send(method, params, session) {
    switch (method) {
      case 'Target.getTargets': return { targetInfos: pages };
      case 'Target.createTarget': pages.push(page('other', 'about:blank')); return { targetId: 'other' };
      case 'Target.getTargetInfo': return { targetInfo: pages.find(p => p.targetId === params.targetId) };
      case 'Target.attachToTarget': return { sessionId: params.targetId };
      case 'Page.getFrameTree': return { frameTree: { frame: { id: 'frame', url: pages[0].url } } };
      case 'Page.createIsolatedWorld': return { executionContextId: 1 };
      case 'Runtime.evaluate': return { result: { value: true } };
      case 'Page.getLayoutMetrics': return { cssVisualViewport: { pageX: 0, pageY: 0 } };
      case 'Page.captureScreenshot':
        captureStarted?.resolve();
        await captureWait?.promise;
        return { data: '/9j/2Q==' };
      case 'Input.dispatchMouseEvent':
        mouse.push([session, params.type, params.x, params.y]);
        if (navigateOnPress && params.type === 'mousePressed') pages[0].url = 'https://other.example/';
        return {};
    }
  } }, 'page');
  const send = (op, params) => embedded.receive(JSON.stringify({ view: { op, ...params } }));
  const frame = (width = 640) => send('frame', { width, height: 480 });
  const point = { target: 'page', origin, x: 20.5, y: 42 };
  const drain = () => embedded.activate('not-a-tab');
  let grant, sequence = 0;
  const allow = (id, epoch = views.at(-1).pointer_epoch) => {
    grant = id;
    sequence = 0;
    send('agentgrant', { target: 'page', origin, epoch, grant });
  };
  const action = (op = 'agentclick', params) => send(op, { ...point, grant, sequence: ++sequence, ...params });
  const commit = (url, parentId) => {
    if (!parentId) pages[0].url = url;
    listener('Page.frameNavigated', { frame: { url, parentId } }, 'page');
  };
  send('new');
  send('select', { target: 'page' });
  frame();
  await drain();
  action();
  allow('initial');
  action('agentclick', { target: 'other' });
  action('agentclick', { origin: `${origin}/` });
  action('agentclick', { x: 640 });
  frame(320);
  action(); // Queued against the previous frame dimensions.
  await drain();
  assert.deepEqual(mouse, []);
  assert.equal(pointer.splice(0).filter(e => e.dispatched === false).length, 4);

  captureWait = Promise.withResolvers();
  captureStarted = Promise.withResolvers();
  frame(320);
  await captureStarted.promise;
  action();
  send('agentstop', {});
  captureWait.resolve();
  await drain();
  captureWait = captureStarted = undefined;
  assert.deepEqual(mouse, [], 'Stop must cancel a click waiting behind capture');
  assert.deepEqual(pointer, [], 'No ack for a cancelled grant');

  allow('valid');
  commit('https://iframe.example/', 'parent');
  action('agentmove');
  action();
  await drain();
  assert.deepEqual(mouse.splice(0), ['mouseMoved', 'mousePressed', 'mouseReleased'].map(type => ['page', type, 20.5, 42]));
  assert.deepEqual(pointer.splice(0), [
    { grant: 'valid', sequence: 1, dispatched: true }, { grant: 'valid', sequence: 2, dispatched: true },
  ]);
  for (const url of [`${origin}/same-origin-navigation`, 'https://app.example/']) {
    const oldEpoch = views.at(-1).pointer_epoch;
    const oldGrant = grant;
    commit(url);
    if (url === 'https://app.example/') commit(`${origin}/return`);
    assert.deepEqual(pointer.splice(0), [{ grant: oldGrant }]);
    action();
    allow('stale', oldEpoch); // The last displayed frame is no longer eligible.
    action();
    frame(320);
    await drain();
    assert.notEqual(views.at(-1).pointer_epoch, oldEpoch);
    assert.deepEqual(pointer.splice(0), [{ grant: 'stale' }]);
    assert.deepEqual(mouse, []);
    allow('fresh');
    action('agentmove');
    await drain();
    assert.deepEqual(mouse.splice(0), [['page', 'mouseMoved', 20.5, 42]]);
    assert.deepEqual(pointer.splice(0), [{ grant: 'fresh', sequence: 1, dispatched: true }]);
  }
  send('agentstop');

  for (const url of ['https://app.example/', 'http://app.example:8443/', 'about:blank', 'blob:https://app.example:8443/id']) {
    allow('live-mismatch');
    pages[0].url = url;
    action('agentmove');
    await drain();
    assert.deepEqual(pointer.splice(0), [{ grant: 'live-mismatch' }]);
  }
  assert.deepEqual(mouse, []);
  pages[0].url = `${origin}/return`;

  allow('selection');
  send('select', { target: 'other' });
  send('select', { target: 'page' });
  frame(320);
  action(); // Returning to the same tab does not revive stale input.
  await drain();
  assert.deepEqual(pointer.splice(0), [{ grant: 'selection' }]);
  assert.deepEqual(mouse, []);

  navigateOnPress = true;
  allow('click-navigation');
  action();
  await drain();
  assert.deepEqual(mouse.splice(0), [['page', 'mousePressed', 20.5, 42]]);
  assert.deepEqual(pointer.splice(0), [{ grant: 'click-navigation' }]);
  await embedded.activate('other');
  frame();
  await drain();
  assert.equal(views.at(-1).pointer_epoch, undefined);
});

test('agent async work expires or is discarded on navigation, stop, switch and disconnect', async t => {
  const origin = 'https://fixture.test';
  const target = 'page';
  const records = [], inputs = [];
  const output = new Writable({ write(chunk, _encoding, done) { records.push(JSON.parse(chunk)); done(); } });
  const embedded = createEmbeddedView(output);
  t.after(() => { embedded.close(); output.destroy(); });
  const disconnected = Promise.withResolvers();
  const targetInfo = { targetId: target, type: 'page', title: '', url: origin };
  const frame = { id: 'top', url: origin, loaderId: 'loader' };
  let listener, evaluating, capturing, gate, attaches = 0;
  const chrome = { connected: true, disconnected: disconnected.promise, onEvent(onEvent) { listener = onEvent; },
    async send(method, params) {
      switch (method) {
        case 'Target.getTargets': return { targetInfos: [targetInfo, { ...targetInfo, targetId: 'other' }] };
        case 'Target.createTarget': return { targetId: 'other' };
        case 'Target.getTargetInfo': return { targetInfo };
        case 'Target.attachToTarget': return { sessionId: `session${++attaches}` };
        case 'Page.getFrameTree': return { frameTree: { frame } };
        case 'Page.getLayoutMetrics': return { cssVisualViewport: { pageX: 0, pageY: 0 } };
        case 'Page.captureScreenshot':
          capturing?.resolve();
          if (capturing) await gate.promise;
          return { data: '/9j/2Q==' };
        case 'Page.createIsolatedWorld': return { executionContextId: 1 };
        case 'Runtime.evaluate':
          evaluating?.resolve();
          if (evaluating) await gate.promise;
          return { result: { value: params.expression.includes(',"input",') ? true : { elements: [] } } };
        case 'Input.insertText': inputs.push(params.text); return {};
        case 'Input.dispatchMouseEvent': inputs.push(params.type); return {};
        default: return {};
      }
    } };
  embedded.start(chrome, target);
  const send = (op, body) => embedded.receive(JSON.stringify({ view: { op, ...body } }));
  send('new');
  send('select', { target });
  const capture = () => send('frame', { width: 640, height: 480 });
  const drain = () => embedded.activate('missing');
  capture();
  await drain();
  let epoch = records.at(-1).view.pointer_epoch;
  const allow = grant => send('agentgrant', { target, origin, epoch, grant, mode: 'control' });
  const ask = (grant, sequence, request) => send('agentrequest', { target, origin, grant, sequence, request });

  allow('expiry');
  await drain();
  capturing = Promise.withResolvers();
  gate = Promise.withResolvers();
  capture();
  await capturing.promise;
  ask('expiry', 1, { kind: 'text', text: 'expired' });
  send('agentclick', { target, origin, grant: 'expiry', sequence: 2, x: 10, y: 10 });
  await delay(1050);
  gate.resolve();
  await drain();
  capturing = undefined;
  assert.ok(records.find(record => record.agent?.grant === 'expiry')?.agent.result.error);
  assert.deepEqual(records.find(record => record.pointer?.grant === 'expiry')?.pointer,
    { grant: 'expiry', sequence: 2, dispatched: false });
  ask('expiry', 3, { kind: 'text', text: 'fresh' });
  await drain();
  assert.deepEqual(inputs, ['fresh']);

  for (const cancellation of ['pushState', 'commit', 'stop', 'switch']) {
    allow(cancellation);
    await drain();
    evaluating = Promise.withResolvers();
    gate = Promise.withResolvers();
    ask(cancellation, 1, { kind: 'dom' });
    await evaluating.promise;
    send('agentmove', { target, origin, grant: cancellation, sequence: 2, x: 10, y: 10 });
    ask(cancellation, 3, { kind: 'text', text: 'cancelled' });
    if (cancellation === 'pushState') listener('Page.navigatedWithinDocument', { frameId: frame.id }, 'session1');
    if (cancellation === 'commit') listener('Page.frameNavigated', { frame }, 'session1');
    if (cancellation === 'stop') send('agentstop');
    if (cancellation === 'switch') {
      send('select', { target: 'other' });
      // Stop and renew on the original displayed page before the queued select executes.
      allow('cancelled-renewal');
    }
    gate.resolve();
    await drain();
    evaluating = undefined;
    const replies = records.flatMap(record => record.agent?.grant === cancellation ? [record.agent] : []);
    const ack = records.find(record => record.pointer?.grant === cancellation && record.pointer.sequence);
    assert.deepEqual(inputs, ['fresh']);
    assert.deepEqual(replies, []);
    assert.equal(ack, undefined);
    if (cancellation === 'pushState' || cancellation === 'commit') {
      assert.ok(records.some(record => record.pointer?.grant === cancellation && record.pointer.sequence === undefined));
      capture();
      await drain();
      assert.notEqual(records.at(-1).view.pointer_epoch, epoch);
      epoch = records.at(-1).view.pointer_epoch;
    }
  }
  // Return after a switch; the old epoch/grant must not be revived.
  await embedded.activate(target);
  capture();
  await drain();
  const newEpoch = records.at(-1).view.pointer_epoch;
  assert.notEqual(newEpoch, epoch);
  send('agentgrant', { target, origin, epoch: newEpoch, grant: 'disconnect', mode: 'control' });
  await drain();
  evaluating = Promise.withResolvers();
  gate = Promise.withResolvers();
  ask('disconnect', 1, { kind: 'dom' });
  await evaluating.promise;
  chrome.connected = false;
  disconnected.resolve();
  gate.resolve();
  await drain();
  assert.ok(!records.some(record => record.agent?.grant === 'disconnect'));
});

test('local embedded child pulls real JPEGs and routes input only to the displayed target', { timeout: 30_000 }, async t => {
  const requests = [];
  const port = await listen(t, httpServer((req, res) => {
    requests.push(req.url);
    res.writeHead(200, { 'Content-Type': 'text/html; charset=utf-8' }).end(`<!doctype html>
      <title>${req.url === '/' ? 'Interactive' : 'Next'}</title>
      <style>body { margin: 0; min-height: 1200px; } input,a { display:block;width:140px;height:28px; }</style>
      <input aria-label="Type here"><a href="/next">Next</a>
      <script>
        document.querySelector('input').addEventListener('input', (e) => document.title = e.target.value);
        window.addEventListener('scroll', () => document.title = 'Scrolled');
        document.addEventListener('keydown', (e) => { if (e.key === 'Enter') document.title += '!'; });
      </script>`);
  }));
  const url = `http://127.0.0.1:${port}/`;
  const b = await childBrowser(t, './local-browser.mjs');
  await delay(400);
  assert.equal(b.frames(), 0);
  const first = await b.frame(320, 200);
  assert.equal(first.title, 'about:blank');
  assert.equal(first.url, ''); // The view protocol omits non-HTTP(S) URLs.
  const target = first.target;
  b.op('navigate', { target, url: `http://u:p@127.0.0.1:${port}/private` });
  b.op('navigate', { target, url: 'file:///etc/hosts' });
  assert.equal((await b.frame()).url, '');
  assert.deepEqual(requests, []);
  b.op('Runtime.evaluate', { target, expression: 'document.title = "Not allowed"' });
  b.op('frame', { width: 31, height: 200 });
  await delay(200);
  assert.equal(b.frames(), 2);
  b.op('navigate', { target, url });
  const interactive = await b.until(v => v.title === 'Interactive' && v.url === url && v.pointer_epoch !== undefined);
  assert.equal(interactive.target, target);
  assert.deepEqual(interactive.tabs.map(tab => tab.target), [target]);
  const origin = new URL(url).origin;
  b.op('agentgrant', { target, origin, grant: 'real-chrome', epoch: interactive.pointer_epoch });
  b.op('agentmove', { target, origin, grant: 'real-chrome', sequence: 1, x: 20, y: 12 });
  b.op('agentclick', { target, origin, grant: 'real-chrome', sequence: 2, x: 20, y: 12 });
  b.op('text', { target, text: '한글' });
  b.key(target, 'X', 8);
  b.key(target, 'Backspace');
  b.key(target, 'Enter');
  await b.until(v => v.title === '한글!');
  assert.deepEqual(b.pointer.filter(e => e.dispatched).map(e => e.sequence), [1, 2]);
  b.op('agentstop', {});
  b.op('move', { target, x: 40, y: 40 });
  b.op('wheel', { target, x: 40, y: 40, dx: 0, dy: 300 });
  await b.until(v => v.title === 'Scrolled');
  const beforeReload = requests.filter(path => path === '/').length;
  b.op('reload', { target });
  await b.until(() => requests.filter(path => path === '/').length > beforeReload);
  b.op('wheel', { target, x: 40, y: 40, dx: 0, dy: -1200 });
  await delay(300);
  b.click(target, 20, 42);
  await b.until(v => v.url === `${url}next`);
  b.op('back', { target });
  await b.until(v => v.url === url);
  b.op('forward', { target });
  await b.until(v => v.url === `${url}next`);

  b.op('new');
  const second = await b.frame(1920, 1080);
  assert.notEqual(second.target, target);
  assert.equal(second.tabs.length, 2);
  b.op('navigate', { target, url: `${url}wrong-tab` });
  b.op('select', { target });
  // This input was sent before a frame for the newly selected tab.
  b.op('navigate', { target, url: `${url}not-yet-shown` });
  assert.equal((await b.frame()).url, `${url}next`);
  b.op('close', { target: second.target });
  assert.deepEqual((await b.frame()).tabs.map(tab => tab.target), [target]);
  assert.ok(!requests.some(path => /wrong-tab|not-yet-shown/.test(path)));
  for (let i = 0; i < 12; i++) b.op('new');
  assert.equal((await b.frame()).tabs.length, 12);
});

test('real embedded A2 grants inspect one page and reject replay, secrets and out-of-scope input', { timeout: 30_000 }, async t => {
  const port = await listen(t, httpServer((req, res) => {
    if (req.url.startsWith('/SECRET_PATH')) {
      res.writeHead(201, { 'X-Secret': 'SECRET_HEADER' }).end('SECRET_BODY');
      return;
    }
    if (req.url === '/frame') {
      res.end('SECRET_FRAME');
      return;
    }
    if (req.url === '/clean-next') {
      res.end('<title>Clean replacement</title><main id="published">New public text</main>');
      return;
    }
    if (req.url === '/next') {
      res.writeHead(200, { 'Content-Type': 'text/html' }).end(`<!doctype html><title>Next document</title>
        <input type="password" autofocus><main id="published"></main><script>
          document.querySelector('input').oninput = event => {
            published.textContent = event.target.value;
            event.target.remove();
            document.title = 'Mirrored';
          };
        </script>`);
      return;
    }
    res.writeHead(200, { 'Content-Type': 'text/html; charset=utf-8' }).end(`<!doctype html>
      <title>Agency</title><style>body { min-height: 1500px } #sample { background: rgb(10, 20, 30); color: white }
        iframe { position: absolute; left: 350px; top: 250px; width: 130px; height: 40px; border: 0 }
      </style>
      <main id="sample">Public sample text</main><p class="a${'é'.repeat(127)} ${'é'.repeat(128)}">Unicode match</p>
      <p style="visibility:hidden">Invisible marker</p><canvas width="30" height="30"></canvas>
      <p style="width:2em;overflow:hidden;white-space:nowrap">Clipped suffix hidden</p>
      <div style="position:relative"><span>Covered text</span><div style="position:absolute;inset:0;background:red;pointer-events:none"></div></div>
      <button id="events">Events</button><button id="sensitive">Sensitive</button><button id="nested">Frame</button>
      <button id="generated">Overlay</button><button id="remove">Remove</button>
      <script>
        generated.onclick = () => {
          const existing = document.getElementById('overlay');
          if (existing) { existing.remove(); return; }
          const style = document.createElement('style');
          style.id = 'overlay';
          style.textContent = '#sample { position:relative } #sample::after { content:""; position:absolute; inset:0; background:red; pointer-events:none }';
          document.head.append(style);
        };
        remove.onclick = () => {
          document.querySelector('input').remove();
          document.querySelector('[data-private]').remove();
          history.replaceState(null, '', '/');
        };
        console.debug('Before grant');
        sensitive.onclick = () => {
          const input = document.createElement('input');
          input.value = 'wrong';
          document.body.append(input);
          input.focus();
          input.oninput = () => document.title = input.value;
          const mirror = document.createElement('div');
          mirror.textContent = input.value;
          document.body.append(mirror);
          const flagged = document.createElement('span');
          flagged.dataset.private = '';
          flagged.textContent = 'SECRET_PRIVATE';
          document.body.append(flagged);
          history.pushState(null, '', '?short#ref');
        };
        document.onkeydown = event => { if (event.key === 'Enter') document.title = 'Enter delivered'; };
        window.onscroll = () => document.title = 'Agent scrolled';
        events.onclick = () => {
          console.info('Fixture ready');
          console.warn(document.querySelector('input')?.value ?? 'tiny', location.search.slice(1), { value: 'SECRET_OBJECT' });
          fetch('/SECRET_PATH?q=SECRET_QUERY', { method: 'POST', body: 'SECRET_PAYLOAD', headers: { 'X-Secret': 'SECRET_REQ' } });
          fetch('http://localhost:${port}/SECRET_PATH').catch(() => {});
          setTimeout(() => { throw new TypeError('SECRET_EXCEPTION'); }, 0);
        };
        nested.onclick = () => {
          const frame = document.createElement('iframe');
          frame.src = 'http://localhost:${port}/frame';
          document.body.append(frame);
          frame.focus();
        };
      </script>`);
  }));
  const b = await childBrowser(t, './local-browser.mjs');
  const { target } = await b.frame();
  const origin = `http://127.0.0.1:${port}`;
  b.op('navigate', { target, url: `${origin}/` });
  const { pointer_epoch: epoch } = await b.until(v => v.title === 'Agency' && v.pointer_epoch !== undefined);
  let grant, sequence;
  const allow = (id, mode, scope = epoch) => {
    grant = id;
    sequence = 0;
    b.op('agentgrant', { target, origin, epoch: scope, grant, ...(mode === undefined ? {} : { mode }) });
  };
  const send = (request, n = ++sequence) => b.op('agentrequest', { target, origin, grant, sequence: n, request });
  const ask = async (request, n = ++sequence) => {
    send(request, n);
    await b.frame();
    const reply = b.agent.find(e => e.grant === grant && e.sequence === n);
    assert.ok(reply, `No agent reply for ${grant}/${n}`);
    assert.ok(Buffer.byteLength(JSON.stringify(reply.result)) <= 524288);
    return reply.result;
  };
  for (const [id, mode] of [['invalid', null], ['typo', 'observe '], ['legacy', undefined]]) {
    allow(id, mode);
    send({ kind: 'dom' });
    await b.frame();
    assert.equal(b.agent.some(e => e.grant === id), false);
  }
  allow('observe', 'observe');
  const dom = await ask({ kind: 'dom' });
  assert.ok(dom.data.some(e => e.selector === 'main#sample' && e.html.includes('Public sample text')));
  const css = await ask({ kind: 'css', selector: 'main#sample' });
  assert.equal(css.data.backgroundColor, 'rgb(10, 20, 30)');
  assert.ok((await ask({ kind: 'dom', selector: `.a${'é'.repeat(127)}` })).data.some(e => e.html.includes('Unicode match')));
  assert.ok((await ask({ kind: 'dom', selector: `.${'é'.repeat(128)}` })).error, '257-byte selector rejected');
  for (const request of [{ kind: 'dom', selector: 'main:has(+input[value])' }, { kind: 'css', selector: '[hidden]' },
    { kind: 'text', text: 'Do not type' }, { kind: 'scroll', dx: 0, dy: 200 }, { kind: 'key', key: 'Enter' }]) {
    assert.ok((await ask(request)).error);
  }
  b.op('agentclick', { target, origin, grant, sequence: ++sequence, x: 20, y: 12 });
  send({ kind: 'dom' }, sequence); // pointer and request share the replay window
  await b.frame();
  assert.equal(b.pointer.find(e => e.grant === grant && e.sequence === sequence)?.dispatched, false);
  assert.equal(b.agent.some(e => e.grant === grant && e.sequence === sequence), false);
  const projected = await ask({ kind: 'screenshot' });
  assert.deepEqual([projected.width, projected.height], [640, 480]);
  assert.equal(Buffer.from(projected.jpeg, 'base64').readUInt16BE(0), 0xffd8);
  assert.deepEqual((await ask({ kind: 'console' })).data, []);
  const find = (id, result = dom) => result.data.find(node => node.selector?.endsWith(`#${id}`)).bounds;
  const userClick = id => {
    const [x, y, width, height] = find(id);
    b.click(target, x + width / 2, y + height / 2);
  };
  userClick('generated');
  const covered = await ask({ kind: 'dom', selector: 'main#sample' });
  assert.equal(covered.data[0].html, '<main></main>');
  userClick('generated');
  userClick('events');
  let logs, network;
  for (let i = 0; i < 10; i++) {
    logs = (await ask({ kind: 'console' })).data;
    network = (await ask({ kind: 'network' })).data;
    if (logs.some(e => e.category === 'TypeError') && network.some(e => e.category === 'cors')) break;
  }
  assert.ok(logs.some(e => e.level === 'info' && e.args[0] === 'string' && e.line > 0));
  assert.ok(logs.some(e => e.category === 'TypeError' && e.column > 0));
  assert.ok(network.some(e => e.method === 'POST' && e.origin === origin && e.type === 'Fetch' &&
    network.some(res => res.id === e.id && res.status === 201 && res.elapsedMs >= 0)));
  assert.ok(network.some(e => e.origin === 'cross-origin' && network.some(res => res.id === e.id && res.category === 'cors')));
  assert.doesNotMatch(JSON.stringify([dom, css, logs, network]), /SECRET_|Before grant|tiny|Invisible marker|Clipped suffix|Covered text/);
  b.op('agentstop');
  allow('control', 'control');
  assert.deepEqual((await ask({ kind: 'console' })).data, []);
  userClick('sensitive');
  const sameDocument = await b.until(v => v.url.endsWith('?short#ref') && v.pointer_epoch !== undefined);
  assert.notEqual(sameDocument.pointer_epoch, epoch);
  assert.ok(b.pointer.some(e => e.grant === 'control' && e.sequence === undefined));
  send({ kind: 'dom' });
  await b.frame();
  assert.equal(b.agent.some(e => e.grant === 'control' && e.sequence === sequence), false);
  allow('control-reenabled', 'control', sameDocument.pointer_epoch);
  const structural = await ask({ kind: 'dom' });
  assert.ok(structural.data.some(e => e.html === '<main></main>'));
  const protectedJpeg = await ask({ kind: 'screenshot' });
  userClick('events');
  logs = (await ask({ kind: 'console' })).data;
  assert.ok(logs.some(e => e.level === 'warning'), 'regrant must reattach to the default execution context');
  assert.doesNotMatch(JSON.stringify(logs), /wrong|short|SECRET_/);
  // Refocus the input via the user's path. Its predecessor buttons are inline on the same row.
  const [x, y, width] = find('remove');
  b.click(target, x + width + 10, y + 8);
  assert.ok((await ask({ kind: 'text', text: 'é'.repeat(513) })).error);
  assert.equal((await ask({ kind: 'text', text: 'é'.repeat(512) })).data, true);
  assert.match((await b.frame()).title, /é/u);
  assert.equal((await ask({ kind: 'key', key: 'Enter' })).data, true);
  assert.equal((await b.frame()).title, 'Enter delivered');
  assert.equal((await ask({ kind: 'scroll', dx: 0, dy: 300 })).data, true);
  await b.until(v => v.title === 'Agent scrolled');
  b.op('wheel', { target, x: 32, y: 32, dx: 0, dy: -500 });
  await delay(300);
  userClick('nested');
  await delay(300);
  assert.ok((await ask({ kind: 'text', text: 'No frame input' })).error);
  const withFrame = await ask({ kind: 'screenshot' });
  for (const [label, reply] of [['before iframe', protectedJpeg], ['with iframe', withFrame]]) {
    assert.ok(!reply.error && typeof reply.jpeg === 'string' && reply.jpeg.startsWith('/9j/'),
      `expected a successful protected JPEG ${label}`);
  }
  assert.ok(withFrame.jpeg === protectedJpeg.jpeg, 'input and frame pixels must not affect the protected screenshot');
  userClick('remove');
  const reverted = await b.until(v => v.url === `${origin}/` && v.pointer_epoch !== undefined);
  assert.notEqual(reverted.pointer_epoch, sameDocument.pointer_epoch);
  allow('control-after-removal', 'control', reverted.pointer_epoch);
  const afterRemoval = await ask({ kind: 'dom', selector: 'main#sample' });
  assert.equal(afterRemoval.data[0].html, '<main></main>', 'observed edits taint the document even after field removal');
  b.op('navigate', { target, url: `${origin}/next` });
  const next = await b.until(v => v.title === 'Next document' && v.pointer_epoch !== undefined);
  assert.notEqual(next.pointer_epoch, epoch);
  const oldSequence = ++sequence;
  send({ kind: 'dom' }, oldSequence);
  await b.frame();
  assert.ok(b.pointer.some(e => e.grant === 'control-after-removal' && e.sequence === undefined));
  assert.ok(!b.agent.some(e => e.grant === 'control-after-removal' && e.sequence === oldSequence));
  b.op('text', { target, text: 'shortvalue' });
  await b.until(v => v.title === 'Mirrored');
  allow('replacement', 'control', next.pointer_epoch);
  const nextDom = await ask({ kind: 'dom', selector: 'main#published' });
  assert.equal(nextDom.data[0].html, '<main></main>', 'an edit before rebind taints the replacement even after field removal');
  b.op('navigate', { target, url: `${origin}/clean-next` });
  const clean = await b.until(v => v.title === 'Clean replacement' && v.pointer_epoch !== undefined);
  assert.notEqual(clean.pointer_epoch, next.pointer_epoch);
  allow('clean', 'control', clean.pointer_epoch);
  assert.equal((await ask({ kind: 'dom', selector: 'main#published' })).data[0].html, '<main>New public text</main>');
});

test('embedded service child opens one page and shares the approved proxy across tabs', { timeout: 30_000 }, async t => {
  const localHits = [];
  const requests = [];
  const localPort = await listen(t, httpServer((req, res) => { localHits.push(req.url); res.end('LOCAL'); }));
  const remotePort = await listen(t, httpServer((req, res) => {
    requests.push(req.url);
    res.writeHead(200, { 'Content-Type': 'text/html; charset=utf-8' }).end(`<!doctype html><title>REMOTE ${req.url}</title>`);
  }));
  const token = randomBytes(32).toString('hex');
  const serviceId = `svc_${randomUUID()}`;
  const grantId = `svc_${randomUUID()}`;
  const bridgePort = await listen(t, createServer(socket => {
    let partial = '';
    socket.on('error', () => socket.destroy());
    socket.on('data', function handshake(chunk) {
      partial += chunk;
      if (!partial.includes('\n')) return;
      socket.off('data', handshake);
      assert.ok([serviceId, grantId].some(id => partial === JSON.stringify({ token, serviceId: id }) + '\n'));
      const upstream = createConnection(remotePort, '127.0.0.1', () => {
        socket.write(Buffer.from([1]));
        socket.pipe(upstream).pipe(socket);
      });
      upstream.on('error', () => socket.destroy());
      socket.once('close', () => upstream.destroy());
    });
  }));
  const url = `http://127.0.0.1:${localPort}/`;
  const b = await childBrowser(t, './service-browser.mjs');
  b.send({ bridgePort, token, url, services: [{ serviceId, protocol: 'tcp', port: localPort }] });
  const dev = await b.until(v => v.title === 'REMOTE /');
  assert.deepEqual(dev.tabs.map(tab => tab.target), [dev.target]);

  b.send({ grant: { serviceId: grantId, protocol: 'tcp', port: remotePort } });
  b.send({ revoke: grantId });
  b.op('new');
  const newPage = await b.frame();
  b.op('navigate', { target: newPage.target, url: `${url}second` });
  await b.until(v => v.title === 'REMOTE /second');
  assert.equal(requests.filter(path => path === '/').length, 1);
  assert.ok(requests.includes('/second'));
  assert.deepEqual(localHits, []);
});
