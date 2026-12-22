import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { createInterface } from 'node:readline';
import { fileURLToPath } from 'node:url';
import { test } from 'node:test';
import { launchChrome } from './runtime.mjs';

const script = fileURLToPath(new URL('./embedded.mjs', import.meta.url));
const target = 'cef-page';
const origin = 'https://example.test';
const viewport = { width: 800, height: 500 };
const bounds = [10, 20, 30, 40];
const methods = new Set([
  'Page.enable', 'Page.getFrameTree', 'Page.getLayoutMetrics', 'Page.createIsolatedWorld',
  'Page.addScriptToEvaluateOnNewDocument', 'Page.captureScreenshot', 'Runtime.evaluate',
  'Runtime.enable', 'Runtime.disable', 'Network.enable', 'Network.disable', 'Input.dispatchMouseEvent',
]);

function imageHeader(format, width, height) {
  const png = format === 'png';
  const raw = Buffer.from(png ? '89504e470d0a1a0a0000000d494844520000000000000000' : 'ffd8ffc00008080000000001', 'hex');
  if (png) {
    raw.writeUInt32BE(width, 16);
    raw.writeUInt32BE(height, 20);
  } else {
    raw.writeUInt16BE(height, 7);
    raw.writeUInt16BE(width, 9);
  }
  return raw.toString('base64');
}

function fakeCef(t, dispatch) {
  const child = spawn(process.execPath, [script, '--cef-private'], { stdio: ['pipe', 'pipe', 'inherit'] });
  const exit = once(child, 'exit');
  t.after(async () => {
    child.stdin.end();
    await exit;
  });
  const commands = [];
  const outputs = [];
  const waiting = [];
  const state = { frame: { id: 'main', loaderId: 'loaded', url: `${origin}/page`, urlFragment: '#fragment' },
    zoom: 1.25, dpr: 2.5, cssWidth: 640, cssHeight: 400, imageWidth: 800, imageHeight: 500 };
  const write = record => child.stdin.write(JSON.stringify(record) + '\n');
  const event = (method, params) => write({ cef: { method, params } });
  const reply = (id, result) => write({ cef: { id, result } });
  const command = view => write({ view });
  const next = match => {
    const found = outputs.findIndex(match);
    if (found >= 0) return Promise.resolve(outputs.splice(found, 1)[0]);
    return new Promise(resolve => waiting.push({ match, resolve }));
  };
  createInterface({ input: child.stdout }).on('line', line => {
    const output = JSON.parse(line);
    if (!output.cef) {
      const index = waiting.findIndex(({ match }) => match(output));
      if (index < 0) outputs.push(output);
      else waiting.splice(index, 1)[0].resolve(output);
      return;
    }
    const { id, method, params } = output.cef;
    assert.deepEqual(Object.keys(output.cef).sort(), ['id', 'method', 'params']);
    assert.ok(Number.isSafeInteger(id) && id > (commands.at(-1)?.id ?? 0));
    assert.ok(methods.has(method), `unexpected private CDP method: ${method}`);
    commands.push(output.cef);
    if (dispatch) {
      void dispatch(method, params).then(result => reply(id, result), () => write({ cef: { id, error: {} } }));
      return;
    }
    if (state.hold?.(output.cef)) return;
    let result = {};
    if (method === 'Page.getFrameTree') result = { frameTree: { frame: state.frame } };
    if (method === 'Page.getLayoutMetrics') result = { cssVisualViewport: {
      pageX: 8, pageY: 24, scale: 1, zoom: state.zoom, clientWidth: state.cssWidth, clientHeight: state.cssHeight,
    } };
    if (method === 'Page.createIsolatedWorld') result = { executionContextId: 9 };
    if (method === 'Page.captureScreenshot') {
      const crop = state.offscreen && params.clip.width !== state.imageWidth;
      result = { data: crop ? imageHeader(params.format, state.cropWidth ?? 38, 50) : imageHeader(params.format, state.imageWidth, state.imageHeight) };
      state.onCapture?.();
    }
    if (method === 'Runtime.enable') event('Runtime.executionContextCreated', { context: {
      id: 10, auxData: { isDefault: true, frameId: state.frame.id },
    } });
    if (method === 'Runtime.evaluate') {
      const { expression } = params;
      const value = expression.startsWith('({cssWidth:')
        ? { cssWidth: state.cssWidth, cssHeight: state.cssHeight, dpr: state.dpr, title: 'CEF only' }
        : expression.startsWith('(function annotationPage')
          ? expression.includes(')("hit",') ? { bounds }
            : expression.includes(')("reflow",') ? { viewport: [state.cssWidth, state.cssHeight], bounds: [state.reflowBounds, null] } : {
            url: `${origin}/page`, viewport: [state.cssWidth, state.cssHeight], scroll: [8, 24],
            marks: [{ bounds: state.offscreen ? [10, 600, 30, 40] : bounds }],
            ...(state.offscreen && { clips: [[18, 624, 30, 40]] }),
          }
          : expression.includes(',"input",') ? true : { width: 640, height: 400,
            elements: [{ tag: 'div', bounds, text: [], backgroundColor: 'rgb(200, 80, 30)' }] };
      result = { result: { value } };
    }
    reply(id, result);
  });
  const view = async (op, captureId, size = viewport) => {
    command({ op, ...size, captureId });
    return (await next(item => item.view?.captureId === captureId)).view;
  };
  return { child, exit, command, write, event, next, state, commands, outputs, view };
}

function scope(view) {
  return { target: view.target, origin, grant: 'local-grant' };
}

function grant(cef, view, mode = 'control') {
  cef.command({ op: 'agentgrant', ...scope(view), epoch: view.pointer_epoch, mode });
}

async function inspect(cef, view, sequence, kind) {
  cef.command({ op: 'agentrequest', ...scope(view), sequence, request: { kind } });
  return (await cef.next(item => item.agent?.sequence === sequence)).agent.result;
}

test('CEF uses one page and policy session; metadata has no pixels and live grants gate input', { timeout: 15_000 }, async t => {
  const cef = fakeCef(t);
  for (const view of [{ op: 'new' }, { op: 'stream', ...viewport, captureId: 9 }, { op: 'initialnavigate', url: origin },
    { op: 'agentrequest', ...scope({ target }), sequence: 99, request: { kind: 'dom' } }]) cef.command(view);
  cef.write({ cef: { id: 999, method: 'Target.getTargets', params: {} } });
  const probe = await cef.view('probe', 1);
  assert.deepEqual(probe, { target, url: `${origin}/page#fragment`, title: 'CEF only', ...viewport, jpeg: '', captureId: 1,
    pointer_epoch: probe.pointer_epoch, tabs: [{ target, title: 'CEF only' }] });
  assert.ok(Number.isInteger(probe.pointer_epoch));
  assert.ok(!cef.commands.some(cmd => cmd.method === 'Page.captureScreenshot' || cmd.method === 'Runtime.enable'));
  grant(cef, probe, 'observe');
  assert.deepEqual(await inspect(cef, probe, 1, 'dom'), { data: [{ tag: 'div', bounds, html: '<div></div>' }] });
  const projection = await inspect(cef, probe, 2, 'screenshot');
  assert.match(projection.jpeg, /^\/9j\//);
  assert.deepEqual([projection.width, projection.height], [640, 400]);
  assert.ok(!cef.commands.some(cmd => cmd.method === 'Page.captureScreenshot'));
  cef.event('Runtime.consoleAPICalled', { executionContextId: 10, timestamp: Date.now() + 1000,
    type: 'log', args: [{ type: 'string', value: 'not allowed to leave the worker' }] });
  assert.deepEqual((await inspect(cef, probe, 3, 'console')).data.map(({ args }) => args), [['string']]);
  cef.command({ op: 'agentclick', ...scope(probe), sequence: 4, x: 100, y: 50 });
  assert.equal((await cef.next(item => item.pointer?.sequence === 4)).pointer.dispatched, false);

  grant(cef, probe);
  for (const [sequence, op] of ['agentmove', 'agentclick'].entries()) {
    cef.command({ op, ...scope(probe), sequence: sequence + 1, x: 100, y: 50 });
    assert.equal((await cef.next(item => item.pointer?.sequence === sequence + 1)).pointer.dispatched, true);
  }
  assert.deepEqual(cef.commands.filter(cmd => cmd.method === 'Input.dispatchMouseEvent').map(({ params }) =>
    [params.type, params.x, params.y]), [['mouseMoved', 80, 40], ['mousePressed', 80, 40], ['mouseReleased', 80, 40]]);

  // A resize not yet acknowledged by Native must not dispatch through stale coordinates.
  cef.state.cssWidth = 700;
  cef.command({ op: 'agentclick', ...scope(probe), sequence: 3, x: 100, y: 50 });
  assert.equal((await cef.next(item => item.pointer?.sequence === 3)).pointer.dispatched, false);
  cef.state.cssWidth = 640;
  cef.state.frame.urlFragment = '#same-document';
  cef.event('Page.navigatedWithinDocument', { frameId: cef.state.frame.id, url: `${origin}/page#same-document` });
  await cef.next(item => item.pointer && !item.pointer.sequence);
  await cef.next(item => item.viewInvalidated);
  const sameDocument = await cef.view('probe', 2);
  assert.notEqual(sameDocument.pointer_epoch, probe.pointer_epoch);
  grant(cef, probe);
  assert.deepEqual((await cef.next(item => item.pointer && !item.pointer.sequence)).pointer, { grant: scope(probe).grant });
  grant(cef, sameDocument);
  assert.deepEqual(await inspect(cef, sameDocument, 1, 'network'), { data: [] });
  cef.state.frame = { ...cef.state.frame, loaderId: 'reload' };
  cef.event('Page.frameNavigated', { frame: cef.state.frame });
  assert.deepEqual((await cef.next(item => item.pointer && !item.pointer.sequence)).pointer, { grant: scope(probe).grant });
  await cef.next(item => item.viewInvalidated);
  const next = await cef.view('probe', 3);
  assert.notEqual(next.pointer_epoch, sameDocument.pointer_epoch);
  assert.equal(cef.commands.filter(cmd => cmd.method === 'Page.enable').length, 1);
  grant(cef, next);
  assert.deepEqual(await inspect(cef, next, 1, 'network'), { data: [] });
  cef.command({ op: 'agentstop' });
  cef.command({ op: 'agentclick', ...scope(next), sequence: 2, x: 100, y: 50 });
  await cef.view('probe', 4);
  assert.equal(cef.commands.filter(cmd => cmd.method === 'Input.dispatchMouseEvent').length, 3);
  assert.equal(cef.commands.filter(cmd => cmd.method === 'Network.disable').length, 4);
});

test('CEF annotation images and marks match logical dimensions at Retina DPR and browser zoom', { timeout: 3500 }, async t => {
  const cef = fakeCef(t);
  const frame = await cef.view('frame', 1);
  assert.ok(frame.annotation_revision);
  assert.equal(frame.jpeg, imageHeader('jpeg', 800, 500));
  const capture = cef.commands.find(cmd => cmd.method === 'Page.captureScreenshot');
  assert.deepEqual(capture.params.clip, { x: 10, y: 30, width: 800, height: 500, scale: 0.5 });
  const annotation = async (op, id, args) => {
    cef.command({ op, target, id, revision: frame.annotation_revision, ...args });
    return (await cef.next(item => item.annotation?.id === id)).annotation;
  };
  const hit = await annotation('annotationhit', 1, { x: 100, y: 50, pin: 1 });
  assert.deepEqual(hit.hit.bounds, [13, 25, 38, 50]);
  assert.ok(cef.commands.some(({ params }) => params.expression?.startsWith('(function annotationPage') &&
    params.expression.includes('"x":80,"y":40') && params.expression.includes('"frozen":true')));
  const review = await annotation('annotationcapture', 2, { pins: [1] });
  assert.deepEqual(review.capture, { url: `${origin}/page`, viewport: [800, 500], scroll: [10, 30],
    marks: [{ bounds: [13, 25, 38, 50] }], png: imageHeader('png', 800, 500) });
  cef.state.offscreen = true;
  const offscreen = await annotation('annotationcapture', 7, { pins: [1] });
  assert.deepEqual(offscreen.capture.crops, [imageHeader('png', 38, 50)]);
  assert.deepEqual(cef.commands.filter(cmd => cmd.method === 'Page.captureScreenshot').at(-1).params.clip,
    { x: 22.5, y: 780, width: 37.5, height: 50, scale: 0.5 });
  cef.state.cropWidth = 40;
  assert.deepEqual((await annotation('annotationcapture', 8, { pins: [1] })).capture.crops, [imageHeader('png', 40, 50)]);
  cef.state.cropWidth = 41;
  assert.deepEqual(await annotation('annotationcapture', 9, { pins: [1] }), {
    id: 9, revision: frame.annotation_revision, failed_pin: 1,
  });
  cef.state.offscreen = false;
  cef.state.onCapture = () => { cef.state.zoom = 1; cef.state.cssWidth = 800; cef.state.cssHeight = 500; };
  assert.deepEqual(await annotation('annotationcapture', 3, { pins: [1] }), { id: 3 });
  delete cef.state.onCapture;
  cef.state.imageWidth = 801;
  const badFrame = new Promise(resolve => { cef.state.onCapture = resolve; });
  cef.command({ op: 'frame', ...viewport, captureId: 2 });
  await badFrame;
  await annotation('annotationcheck', 4, {});
  assert.ok(!cef.outputs.some(item => item.view?.captureId === 2));
  cef.state.imageWidth = 800;
  assert.ok((await cef.view('frame', 3)).jpeg);
  Object.assign(cef.state, { zoom: 1.25, cssWidth: 480, cssHeight: 320, imageWidth: 600, imageHeight: 400,
    reflowBounds: [30, 40, 50, 60] });
  cef.command({ op: 'frame', width: 600, height: 400, captureId: 4 });
  const resized = (await cef.next(item => item.view?.captureId === 4)).view;
  assert.notEqual(resized.annotation_revision, frame.annotation_revision);
  assert.deepEqual(await annotation('annotationreflow', 5, { pins: [1, 2], hits: [1, 2] }), { id: 5 });
  assert.deepEqual(await annotation('annotationreflow', 6, {
    revision: resized.annotation_revision, pins: [1, 2], hits: [1, 2],
  }), { id: 6, revision: resized.annotation_revision, reflow: [[38, 50, 63, 75], null] });
  const expressions = cef.commands.flatMap(cmd => cmd.params.expression ? [cmd.params.expression] : []);
  const key = expression => JSON.parse(expression.match(/"key":("(?:\\.|[^"\\])*")/)[1]);
  assert.equal(key(expressions.find(expr => expr.includes(')("hit",'))),
    key(expressions.find(expr => expr.includes(')("reflow",'))));
});

test('private CEF live annotation runs in a Chromium isolated world and captures clean pixels', { timeout: 20_000 }, async t => {
  const chrome = await launchChrome();
  t.after(() => chrome.close());
  const { targetInfos } = await chrome.send('Target.getTargets');
  const { sessionId } = await chrome.send('Target.attachToTarget', {
    targetId: targetInfos.find(info => info.type === 'page').targetId, flatten: true,
  });
  const cdp = (method, params = {}) => chrome.send(method, params, sessionId);
  const loaded = Promise.withResolvers();
  const expired = Promise.withResolvers();
  const unsubscribe = chrome.onEvent((method, params, session) => {
    if (session !== sessionId) return;
    if (method === 'Page.loadEventFired') loaded.resolve();
    if (method === 'Emulation.virtualTimeBudgetExpired') expired.resolve();
    if (method === 'Fetch.requestPaused') void cdp('Fetch.fulfillRequest', {
      requestId: params.requestId, responseCode: 200,
      responseHeaders: [{ name: 'Content-Type', value: 'text/html' }],
      body: Buffer.from(`<!doctype html><title>Live</title><body style="height:1800px">
        <main id="sample" style="position:absolute;left:40px;top:300px;width:200px;height:100px;background:#eee">Sample</main>
        <aside id="other" style="position:absolute;left:40px;top:460px;width:200px;height:100px">Other</aside>
        <style>html > div { pointer-events: auto !important; position: static !important; }</style>`).toString('base64'),
    });
  });
  t.after(unsubscribe);
  await cdp('Page.enable');
  await cdp('Emulation.setDeviceMetricsOverride', { ...viewport, deviceScaleFactor: 1, mobile: false });
  await cdp('Fetch.enable');
  await cdp('Page.navigate', { url: `${origin}/live` });
  await loaded.promise;
  const evalMain = async expression => (await cdp('Runtime.evaluate', { expression, returnByValue: true, awaitPromise: true })).result.value;
  const boxes = async () => {
    const { root } = await cdp('DOM.getDocument', { depth: -1, pierce: true });
    return root.children.find(node => node.nodeName === 'HTML').children.at(-1)?.shadowRoots?.[0]?.children ?? [];
  };
  let pngCaptures = 0, overlayDuringCapture, moveDuringHit = false, denySuspend = false;
  const cef = fakeCef(t, async (method, params) => {
    if (method === 'Page.captureScreenshot') {
      pngCaptures++;
      overlayDuringCapture = (await boxes()).length;
    }
    if (denySuspend && params.expression?.startsWith('(function liveAnnotationOverlay') && params.awaitPromise) {
      return { result: { value: false } };
    }
    const result = await cdp(method, params);
    if (moveDuringHit && params.expression?.startsWith('(function annotationPage')) await evalMain('scrollBy(0, 10)');
    return result;
  });
  let frame = await cef.view('annotationlive', 1);
  assert.equal(frame.jpeg, '');
  assert.ok(frame.annotation_revision);
  assert.ok(!cef.commands.some(({ method }) => method === 'Page.captureScreenshot'));
  const annotate = async (op, id, fields = {}) => {
    cef.command({ op, target, id, revision: frame.annotation_revision, ...fields });
    return (await cef.next(item => item.annotation?.id === id)).annotation;
  };
  const sync = (active, pins = [], hits = []) => cef.command({ op: 'annotationoverlay', active, pins, hits });
  const paint = () => evalMain('new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)))');
  const labels = async () => (await boxes()).filter(node => !node.attributes.includes('hidden'))
    .map(node => node.children[0].children[0].nodeValue);

  const { frameTree: { frame: { id: frameId } } } = await cdp('Page.getFrameTree');
  const { executionContextId } = await cdp('Page.createIsolatedWorld', { frameId, worldName: 'ddg-native-annotation' });
  const evalIsolated = async expression => (await cdp('Runtime.evaluate', {
    contextId: executionContextId, expression, returnByValue: true,
  })).result.value;
  await evalIsolated(`globalThis.hoverSignals = [];
    const listen = globalThis.addEventListener;
    globalThis.addEventListener = function(type, callback, options) {
      if (type === 'pointermove') hoverSignals.push(options.signal);
      listen.call(this, type, callback, options);
    };`);
  const move = (x, y) => cdp('Input.dispatchMouseEvent', { type: 'mouseMoved', x, y }); // Test-only renderer input.
  sync(true);
  await annotate('annotationcheck', 10); // Worker FIFO barrier; there is no capture to confirm.
  await evalMain('scrollTo(0, 200)');
  const commandCount = cef.commands.length;
  await evalMain(`dispatchEvent(new PointerEvent('pointermove', {clientX:60,clientY:120,pointerType:'mouse'}));
    document.elementFromPoint(60,120).dispatchEvent(new MouseEvent('click', {bubbles:true}));`);
  await paint();
  assert.deepEqual(await labels(), []);
  assert.ok(!cef.outputs.some(item => item.annotation));
  await move(59, 119);
  await move(60, 120);
  await paint();
  assert.deepEqual(await labels(), ['main 200 × 100']);
  assert.deepEqual(cef.commands.slice(commandCount).filter(({ params }) => !params.expression?.includes(')("renew",')), []);
  assert.deepEqual(await annotate('annotationhit', 9, { x: 60, y: 120, pin: 0 }), { id: 9 });
  assert.ok(!cef.commands.slice(commandCount).some(({ params }) => params.expression?.startsWith('(function annotationPage')));
  const hit = await annotate('annotationhit', 11, { x: 60, y: 120, pin: 1 });
  assert.equal(hit.hit.id, 'sample');
  assert.deepEqual(hit.hit.bounds, [40, 100, 200, 100]);
  await paint();
  assert.deepEqual(await labels(), ['main 200 × 100']);
  assert.deepEqual(await evalMain(`[
    document.documentElement.lastElementChild.shadowRoot,
    typeof globalThis.ddgNativeAnnotationOverlay,
    document.elementFromPoint(60, 120).id
  ]`), [null, 'undefined', 'sample']);
  await evalMain(`dispatchEvent(new PointerEvent('pointerout', {pointerType:'mouse'})); scrollTo(0, 350)`);
  await paint();
  assert.deepEqual(await labels(), ['aside 200 × 100']);
  sync(true, [1], [11]);
  await annotate('annotationcheck', 12);
  await move(90, 120);
  await evalMain(`scrollTo(0, 250); document.getElementById('sample').style.left = '75px'`);
  await paint();
  assert.deepEqual(await labels(), ['main 200 × 100', '1']);
  assert.deepEqual(await evalIsolated('hoverSignals.map(s => s.aborted)'), [false]);
  const box = (await boxes())[1];
  assert.match(box.attributes.join(' '), /left: 75px; top: 50px/);

  const resize = async (height, id) => {
    const size = { ...viewport, height };
    await cdp('Emulation.setDeviceMetricsOverride', { ...size, deviceScaleFactor: 1, mobile: false });
    const previous = frame.annotation_revision;
    frame = await cef.view('annotationlive', id, size);
    assert.notEqual(frame.annotation_revision, previous);
    assert.deepEqual((await annotate('annotationreflow', id, { pins: [1], hits: [11] })).reflow, [[75, 50, 200, 100]]);
    sync(true, [1], [11]);
    await annotate('annotationcheck', id + 1);
  };
  await resize(440, 40); // Opening/closing the Native comment dock changes the renderer viewport.
  // Page pseudo-elements can override the pointer-events inherited from the overlay host.
  await evalMain(`{
    const rules = document.createElement('style');
    rules.textContent = 'html > div[aria-hidden=true]::before, html > div[aria-hidden=true]::after { content: "" !important; position: absolute; inset: 0; pointer-events: auto !important; }';
    document.head.append(rules);
  }`);
  const overlayStyle = await evalMain(`{
    const host = document.documentElement.lastElementChild;
    const style = getComputedStyle(host);
    [style.position, style.pointerEvents, host.offsetWidth, host.offsetHeight,
      document.elementFromPoint(90, 90).id, document.elementFromPoint(700, 400).localName];
  }`);
  assert.deepEqual(overlayStyle, ['fixed', 'none', viewport.width, 440, 'sample', 'body']);
  const selectOther = async id => {
    await move(90, 230);
    await paint();
    assert.deepEqual(await labels(), ['aside 200 × 100', '1']);
    const { hit } = await annotate('annotationhit', id, { x: 90, y: 230, pin: 2 });
    assert.equal(hit?.id, 'other');
    assert.deepEqual(hit.bounds, [40, 210, 200, 100]);
    sync(true, [1, 2], [11, id]);
    await annotate('annotationcheck', id + 1);
    await paint();
    assert.deepEqual(await labels(), ['aside 200 × 100', '1', '2']);
    assert.match((await boxes())[2].attributes.join(' '), /width: 200px; height: 100px/);
    assert.equal(await evalMain('document.elementFromPoint(90, 230).id'), 'other');
  };
  await selectOther(42);
  // Cancel can arrive while the Native dock's viewport change is not yet remeasured.
  await cdp('Emulation.setDeviceMetricsOverride', { ...viewport, deviceScaleFactor: 1, mobile: false });
  sync(true, [1], [11]);
  await annotate('annotationcheck', 44);
  await paint();
  assert.deepEqual((await labels()).filter(label => /^\d+$/.test(label)), ['1']);
  await resize(viewport.height, 45);
  await selectOther(47); // The slot is immediately reusable on the same DOM.
  sync(true, [1], [11]);
  await annotate('annotationcheck', 49);

  moveDuringHit = true;
  assert.deepEqual(await annotate('annotationhit', 13, { x: 90, y: 230, pin: 1 }), { id: 13 });
  moveDuringHit = false;
  sync(true, [1], [11]); // A rejected reselect of pin 1 must not overwrite the accepted WeakRef.
  denySuspend = true;
  assert.deepEqual(await annotate('annotationcapture', 14, { pins: [1] }), { id: 14 });
  assert.equal(pngCaptures, 0);
  denySuspend = false;
  const { capture } = await annotate('annotationcapture', 15, { pins: [1] });
  assert.ok(capture.png);
  assert.equal(pngCaptures, 1);
  assert.equal(overlayDuringCapture, 0);
  assert.deepEqual(capture.marks[0].bounds, [75, 40, 200, 100]);
  await evalMain('scrollBy(0, 1)');
  assert.deepEqual(await annotate('annotationcheck', 16), { id: 16 });
  sync(true, [1], [11]);
  await annotate('annotationcheck', 17);
  await paint();
  assert.deepEqual(await labels(), ['1']);
  assert.ok((await annotate('annotationcapture', 18, { pins: [1] })).capture);
  assert.deepEqual(await annotate('annotationcheck', 19), { id: 19, revision: frame.annotation_revision });

  sync(true, [1], [11]);
  assert.ok((await annotate('annotationcapture', 20, { pins: [1] })).capture);
  await evalMain(`{
    const input = document.createElement('input');
    input.type = 'password';
    input.style.cssText = 'position:fixed;left:300px;top:10px';
    input.oninput = event => { if (event.isTrusted) input.remove(); };
    document.body.append(input);
  }`);
  assert.deepEqual(await annotate('annotationcheck', 21), { id: 21, revision: frame.annotation_revision });
  assert.deepEqual(await annotate('annotationhit', 31, { x: 310, y: 20, pin: 0 }), { id: 31 });
  assert.ok((await annotate('annotationcapture', 22, { pins: [1] })).capture);
  await evalMain("document.querySelector('input').focus()");
  await cdp('Input.insertText', { text: 'private' });
  assert.equal(await evalMain("document.querySelector('input') === null"), true);
  assert.ok((await annotate('annotationcapture', 32, { pins: [1] })).capture);

  await evalMain(`new Promise(resolve => {
    const frame = document.createElement('iframe');
    frame.style.cssText = 'position:fixed;left:1px;top:1px;width:50px;height:50px';
    frame.srcdoc = '<p>Embedded</p>';
    frame.onload = resolve;
    document.body.append(frame);
  })`);
  cef.event('Page.frameAttached', { frameId: 'nested' });
  sync(true, [1], [11]);
  await annotate('annotationcheck', 23);
  await move(90, 80);
  await paint();
  assert.deepEqual(await labels(), ['main 200 × 100', '1']);
  await move(10, 20);
  await paint();
  assert.deepEqual(await labels(), ['1']);
  assert.deepEqual(await annotate('annotationhit', 24, { x: 10, y: 20, pin: 2 }), { id: 24 });
  assert.deepEqual((await annotate('annotationreflow', 25, { pins: [1], hits: [11] })).reflow, [[75, 39, 200, 100]]);
  assert.ok((await annotate('annotationcapture', 26, { pins: [1] })).capture);
  assert.deepEqual(await annotate('annotationcheck', 33), { id: 33, revision: frame.annotation_revision });
  assert.equal(pngCaptures, 6);
  assert.ok((await annotate('annotationcapture', 34, { pins: [1] })).capture);
  await evalMain("document.querySelector('#sample').setAttribute('data-private', '')");
  assert.deepEqual(await annotate('annotationcheck', 35), { id: 35, revision: frame.annotation_revision, failed_pin: 1 });
  await evalMain("document.querySelector('#sample').removeAttribute('data-private'); document.querySelector('iframe').remove()");
  sync(true, [1], [13]); // Even an exact sync can't promote a hit that failed the worker guard.
  await annotate('annotationcheck', 27);
  await paint();
  assert.deepEqual(await labels(), []);
  assert.deepEqual(await annotate('annotationcapture', 28, { pins: [1] }), { id: 28, revision: frame.annotation_revision, failed_pin: 1 });
  sync(false);
  await annotate('annotationcheck', 29);
  assert.deepEqual(await boxes(), []);
  assert.equal(await evalIsolated('hoverSignals.filter(s => !s.aborted).length'), 0);
  assert.ok(!cef.commands.some(({ method }) => method.startsWith('Input.')));

  sync(true);
  await annotate('annotationcheck', 30);
  assert.deepEqual(await labels(), []);
  assert.equal(await evalIsolated('hoverSignals.filter(s => !s.aborted).length'), 1);
  await move(90, 80);
  await paint();
  assert.deepEqual(await labels(), ['main 200 × 100']);

  // Real compositor at 2× DPR: clip above the viewport, including downscale and exact pixels.
  await cdp('Emulation.setDeviceMetricsOverride', { ...viewport, deviceScaleFactor: 2, mobile: false });
  frame = await cef.view('annotationlive', 60);
  await evalMain(`{
    const block = (id, top, width, color) => {
      const el = document.createElement('section');
      el.id = id;
      el.style.cssText = 'position:absolute;left:280px;top:' + top + 'px;width:' + width + 'px;height:80px;background:' + color;
      document.body.append(el);
    };
    block('upper', 100, 1280, '#ff0000');
    block('lower', 1250, 100, '#00ff00');
    scrollTo(0, 0);
  }`);
  sync(true);
  await annotate('annotationcheck', 61);
  assert.equal((await annotate('annotationhit', 62, { x: 300, y: 125, pin: 3 })).hit.id, 'upper');
  sync(true, [3], [62]);
  await annotate('annotationcheck', 63);
  await evalMain('scrollTo(0, 1200)');
  assert.equal((await annotate('annotationhit', 64, { x: 300, y: 75, pin: 7 })).hit.id, 'lower');
  sync(true, [3, 7], [62, 64]);
  await annotate('annotationcheck', 65);
  const inspectCrop = async png => evalMain(`(async () => {
    const blob = await (await fetch('data:image/png;base64,${png}')).blob();
    const image = await createImageBitmap(blob);
    const canvas = new OffscreenCanvas(image.width, image.height);
    const ctx = canvas.getContext('2d');
    ctx.drawImage(image, 0, 0);
    return [image.width, image.height, [...ctx.getImageData(12, 12, 1, 1).data]];
  })()`);
  const multi = async id => annotate('annotationcapture', id, { pins: [7, 3] });
  const { capture: scrolled } = await multi(66);
  assert.deepEqual(scrolled.scroll, [0, 1200]);
  assert.deepEqual(scrolled.marks.map(mark => mark.bounds), [[280, 50, 100, 80], [280, -1100, 1280, 80]]);
  assert.equal(scrolled.crops[0], null);
  assert.deepEqual(await inspectCrop(scrolled.crops[1]), [1024, 64, [255, 0, 0, 255]]);
  assert.equal(await evalMain('scrollY'), 1200);
  assert.deepEqual(await annotate('annotationcheck', 67), { id: 67, revision: frame.annotation_revision });
  await evalMain('scrollTo(0, 0)');
  const { capture: returned } = await multi(68);
  assert.equal(returned.crops[1], null);
  assert.deepEqual(await inspectCrop(returned.crops[0]), [100, 80, [0, 255, 0, 255]]);
  assert.equal(await evalMain('scrollY'), 0);
  await evalMain(`{
    const lower = document.querySelector('#lower');
    const clip = document.createElement('div');
    clip.style.cssText = 'position:absolute;left:280px;top:1200px;width:100px;height:20px;overflow:hidden';
    lower.replaceWith(clip);
    clip.append(lower);
    lower.style.top = '50px';
    lower.style.left = '0';
  }`);
  assert.deepEqual(await multi(69), { id: 69, revision: frame.annotation_revision, failed_pin: 7 });
  await evalMain(`{
    const lower = document.querySelector('#lower');
    lower.replaceWith(lower.cloneNode());
  }`);
  assert.deepEqual(await multi(70), { id: 70, revision: frame.annotation_revision, failed_pin: 7 });
  cef.child.stdin.end();
  await cef.exit;
  await cdp('Emulation.setVirtualTimePolicy', { policy: 'advance', budget: 10_001 });
  await expired.promise;
  assert.deepEqual(await boxes(), []);
  assert.equal(await evalIsolated('hoverSignals.filter(s => !s.aborted).length'), 0);
});

test('CEF large previews keep logical marks and bound both JPEG and PNG raster', { timeout: 3500 }, async t => {
  const cef = fakeCef(t);
  Object.assign(cef.state, { zoom: 1, dpr: 2, cssWidth: 3840, cssHeight: 2160, imageWidth: 1920, imageHeight: 1080 });
  cef.command({ op: 'frame', width: 3840, height: 2160, captureId: 1 });
  const { view } = await cef.next(item => item.view?.captureId === 1);
  assert.deepEqual([view.width, view.height, view.jpeg], [3840, 2160, imageHeader('jpeg', 1920, 1080)]);
  assert.ok(view.annotation_revision);
  const annotate = async (op, id, fields) => {
    cef.command({ op, target, id, revision: view.annotation_revision, ...fields });
    return (await cef.next(item => item.annotation?.id === id)).annotation;
  };
  const hit = await annotate('annotationhit', 1, { x: 50, y: 25, pin: 1 });
  assert.deepEqual(hit.hit.bounds, bounds);
  const { capture } = await annotate('annotationcapture', 2, { pins: [1] });
  assert.deepEqual(capture.viewport, [3840, 2160]);
  assert.deepEqual(capture.marks[0].bounds, bounds);
  assert.equal(capture.png, imageHeader('png', 1920, 1080));
  assert.deepEqual(cef.commands.filter(cmd => cmd.method === 'Page.captureScreenshot').map(cmd => cmd.params.clip),
    Array(2).fill({ x: 8, y: 24, width: 3840, height: 2160, scale: 0.25 }));
  cef.state.imageWidth = 1900;
  assert.deepEqual(await annotate('annotationcapture', 3, { pins: [1] }), { id: 3 });
});

test('CEF pipe enforces reply limit before a newline', { timeout: 3500 }, async t => {
  const cef = fakeCef(t);
  cef.child.stdin.on('error', () => {});
  cef.child.stdin.write(Buffer.alloc(8 * 1024 * 1024, 0x61));
  assert.deepEqual(await cef.exit, [0, null]);
});
