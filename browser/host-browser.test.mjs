import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { mkdtemp, mkdir, readFile, readdir, realpath, rm, symlink } from 'node:fs/promises';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { createInterface } from 'node:readline';
import test from 'node:test';
import { setTimeout as delay } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';

const entry = fileURLToPath(new URL('host-browser.mjs', import.meta.url));
const failure = { error: 'unavailable' };
const view = (op, fields = {}) => ({ view: { op, ...fields } });
const size = { width: 640, height: 400 };

function worker(root, ...args) {
  const child = spawn(process.execPath, [entry, ...args], {
    stdio: ['pipe', 'pipe', 'pipe'], env: { TMPDIR: root },
  });
  const closed = once(child, 'close');
  const lines = createInterface({ input: child.stdout });
  const output = [];
  const stream = [];
  let stderr = '';
  const ready = new EventTarget();
  lines.on('line', line => {
    const record = JSON.parse(line);
    if (record.stream) stream.push(record.stream);
    else { output.push(record); ready.dispatchEvent(new Event('record')); }
  });
  child.stderr.on('data', chunk => { stderr += chunk; });
  async function next() {
    if (!output.length) await Promise.race([once(ready, 'record', { signal: AbortSignal.timeout(12_000) }), closed]);
    assert.ok(output.length, 'Expected a worker reply');
    return output.shift();
  }
  return {
    next, stream,
    send: raw => child.stdin.write(raw),
    async request(record) { child.stdin.write(JSON.stringify(record) + '\n'); return next(); },
    async close(code = 0) {
      child.stdin.end();
      const [actual, signal] = await closed;
      assert.equal(signal, null);
      assert.equal(actual, code);
      assert.equal(stderr, '');
      assert.deepEqual(output, []);
    },
    async cleanup() { child.kill(); await closed; },
  };
}

async function fixture(t) {
  const root = await realpath(await mkdtemp(join(tmpdir(), 'ddg-host-browser-test-')));
  t.after(() => rm(root, { force: true, recursive: true }));
  const workers = [];
  const start = (...args) => {
    const handle = worker(root, ...args);
    workers.push(handle);
    return handle;
  };
  return { root, start, cleanup: () => Promise.all(workers.map(handle => handle.cleanup())) };
}

async function until(fn) {
  const end = performance.now() + 5000;
  for (;;) {
    const value = await fn();
    if (value) return value;
    assert.ok(performance.now() < end, 'Expected browser condition');
    await delay(30);
  }
}

test('host worker pushes inline compositor frames across actions, commit, hash changes and stop', { timeout: 20_000 }, async t => {
  const { root, start, cleanup } = await fixture(t);
  const server = createServer((req, res) => {
    res.setHeader('Content-Type', 'text/html');
    res.end(`<!doctype html><title>${req.url === '/next' ? 'B' : 'A'}</title>
      <button style="position:absolute;left:0;top:0;width:100px;height:100px" onclick="
        document.body.style.background = location.hash ? 'blue' : 'red'; location.hash = 'changed';">Change</button>`);
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  const url = `http://127.0.0.1:${server.address().port}`;
  try {
    const host = start('--host', join(root, 'stream-profile'));
    assert.deepEqual(await host.next(), { ready: true });
    assert.deepEqual(await host.request(view('annotationlive', { ...size, captureId: 9 })), failure);
    assert.deepEqual(await host.request(view('annotationoverlay', { pins: [], hits: [], active: true })), failure);
    assert.deepEqual(await host.request(view('stream', { ...size, captureId: 0 })), failure);
    assert.deepEqual(await host.request(view('initialnavigate', { url })), {});
    assert.deepEqual(await host.request(view('stream', { ...size, captureId: 10 })), {});
    const first = await until(() => host.stream.find(frame => frame.title === 'A' && frame.annotation_revision));
    assert.match(first.jpeg, /^\/9j\//);
    assert.equal(first.captureId, 10);
    assert.equal(first.width, size.width);
    assert.deepEqual(Object.keys(first).sort(), ['annotation_revision', 'captureId', 'height', 'jpeg', 'tabs', 'target', 'title', 'url', 'width']);
    assert.deepEqual(await host.request(view('navigate', { target: first.target, url: `${url}/next` })), {});
    const next = await until(() => host.stream.find(frame => frame.title === 'B'));
    assert.notEqual(next.target, first.target);
    assert.equal(next.captureId, 10);
    assert.deepEqual(await host.request(view('click', { target: next.target, x: 50, y: 50 })), {});
    const changed = await until(() => host.stream.find(frame => frame.url === `${url}/next#changed`));
    assert.notEqual(changed.target, next.target);
    assert.notEqual(changed.jpeg, next.jpeg);
    assert.equal(changed.captureId, 10);
    assert.deepEqual(await host.request(view('click', { target: next.target, x: 50, y: 50 })), failure);
    assert.deepEqual(await host.request(view('unstream')), {});
    const stopped = host.stream.length;
    assert.deepEqual(await host.request(view('click', { target: changed.target, x: 50, y: 50 })), {});
    await delay(150);
    assert.equal(host.stream.length, stopped);
    assert.deepEqual(await host.request(view('stream', { width: 400, height: 300, captureId: 11 })), {});
    const resized = await until(() => host.stream.find(frame => frame.captureId === 11));
    assert.equal(resized.width, 400);
    assert.equal(resized.height, 300);
    assert.notEqual(resized.jpeg, changed.jpeg);
    await host.close();
  } finally {
    await cleanup();
    await new Promise(resolve => server.close(resolve));
  }
});

function jpegSize(data) {
  const jpeg = Buffer.from(data, 'base64');
  for (let i = 2; i + 8 < jpeg.length && jpeg[i] === 0xff;) {
    if (jpeg[i + 1] === 0xc0) return [jpeg.readUInt16BE(i + 7), jpeg.readUInt16BE(i + 5)];
    i += 2 + jpeg.readUInt16BE(i + 2);
  }
  assert.fail('Missing JPEG dimensions');
}

test('Host CSS viewport is independent of compositor JPEG size and probes never resize it', { timeout: 25_000 }, async t => {
  const { root, start, cleanup } = await fixture(t);
  const server = createServer((_req, res) => {
    res.setHeader('Content-Type', 'text/html');
    res.end(`<!doctype html><script>
      const size = () => document.title = innerWidth + 'x' + innerHeight;
      addEventListener('resize', size); size();
      addEventListener('click', () => document.title = 'clicked ' + innerWidth + 'x' + innerHeight);
    </script>`);
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  const url = `http://127.0.0.1:${server.address().port}`;
  try {
    const host = start('--host', join(root, 'logical-profile'));
    assert.deepEqual(await host.next(), { ready: true });
    assert.deepEqual(await host.request(view('initialnavigate', { url })), {});
    const probe = async () => (await host.request(view('probe', { width: 1024, height: 768 }))).view;
    const initial = await until(async () => {
      const frame = await probe();
      if (/^\d+x\d+$/.test(frame?.title)) return frame;
    });
    assert.equal(initial.title, `${initial.width}x${initial.height}`);
    for (const [captureId, width, height, raster] of [[1, 3840, 2160, [1920, 1080]], [2, 64, 48, [64, 48]]]) {
      assert.deepEqual(await host.request(view('stream', { width, height, captureId })), {});
      const frame = await until(() => host.stream.find(frame => frame.captureId === captureId && frame.title === `${width}x${height}`));
      assert.deepEqual([frame.width, frame.height], [width, height]);
      assert.deepEqual(jpegSize(frame.jpeg), raster);
      const current = await probe();
      assert.deepEqual([current.width, current.height, current.title, current.jpeg], [width, height, `${width}x${height}`, '']);
      assert.deepEqual(await host.request(view('click', { target: frame.target, x: width - 1, y: height - 1 })), {});
      const clicked = await until(async () => (await probe())?.title === `clicked ${width}x${height}`);
      assert.ok(clicked);
      const { view: pulled } = await host.request(view('frame', { width, height, captureId }));
      assert.deepEqual([pulled.width, pulled.height], [width, height]);
      assert.deepEqual(jpegSize(pulled.jpeg), raster);
    }
    await host.close();
  } finally {
    await cleanup();
    await new Promise(resolve => server.close(resolve));
  }
});

test('Host large annotation previews preserve logical bounds and reject stale documents', { timeout: 20_000 }, async t => {
  const { root, start, cleanup } = await fixture(t);
  const server = createServer((_req, res) => {
    res.setHeader('Content-Type', 'text/html');
    res.end(`<!doctype html><title>Annotate</title>
      <button id="sample" style="position:absolute;left:0;top:0;width:200px;height:100px"
        onclick="location.hash='new'; document.title='Changed'">Mark</button>
      <input type="password" value="private" style="position:absolute;left:250px;top:10px">
      <iframe srcdoc="<p>Frame text</p>" style="position:absolute;left:250px;top:50px"></iframe>
      <button style="position:fixed;left:50px;top:200px;width:100px;height:40px"
        onclick="window.scrollTo(0,2500)">Scroll</button>
      <button id="lower" style="position:absolute;left:0;top:2600px;width:100px;height:40px"
        onclick="this.remove(); window.scrollTo(0,0); document.title='Removed'">Remove</button>
      <button style="position:fixed;left:160px;top:200px;width:100px;height:40px" onclick="
        const lower = document.querySelector('#lower'); lower.replaceWith(lower.cloneNode(true)); document.title='Replaced'">Replace</button>
      <div style="height:5500px"></div>
      <script>addEventListener('scroll', () => { if (scrollY === 2500) document.title = 'Scrolled' })</script>`);
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  try {
    const host = start('--host', join(root, 'annotation-profile'));
    assert.deepEqual(await host.next(), { ready: true });
    assert.deepEqual(await host.request(view('initialnavigate', { url: `http://127.0.0.1:${server.address().port}/` })), {});
    assert.deepEqual(await host.request(view('stream', { width: 3840, height: 2160, captureId: 1 })), {});
    const frame = await until(() => host.stream.find(item => item.title === 'Annotate' && item.annotation_revision));
    assert.equal(frame.pointer_epoch, undefined);
    const scope = { target: frame.target, revision: frame.annotation_revision };
    const action = (op, id, fields = {}) => ({ op, id, ...scope, ...fields });
    const owner = '8274709e-8e67-4cb3-9723-b105a76877cb';
    const request = (action, verify = false, captureId = 1) => host.request({ annotation: { action, verify, captureId, owner } });
    assert.deepEqual(await host.request({ view: action('annotationcheck', 1) }), failure);
    assert.deepEqual(await request(action('annotationcheck', 1), false, 2), failure);
    for (const [id, y] of [[4, 20], [5, 70]]) {
      assert.deepEqual(await request(action('annotationhit', id, { x: 260, y, pin: 1 })), { view: { annotation: { id } } });
    }
    const hit = await request(action('annotationhit', 2, { x: 50, y: 50, pin: 1 }));
    assert.equal(hit.view.annotation.hit.id, 'sample');
    const capture = action('annotationcapture', 3, { pins: [1] });
    const preview = (await request(capture)).view.annotation;
    assert.equal(preview.capture.marks[0].id, 'sample');
    assert.deepEqual(preview.capture.viewport, [3840, 2160]);
    assert.deepEqual(preview.capture.marks[0].bounds, [0, 0, 200, 100]);
    const png = Buffer.from(preview.capture.png, 'base64');
    assert.equal(png.toString('ascii', 12, 16), 'IHDR');
    assert.deepEqual([png.readUInt32BE(16), png.readUInt32BE(20)], [1920, 1080]);
    assert.deepEqual(await request(capture, true), { view: { annotation: { id: 3, revision: scope.revision } } });
    assert.deepEqual(await request(capture, true), { view: { annotation: { id: 3 } } });
    assert.ok((await request(capture)).view.annotation.capture);
    assert.deepEqual(await host.request(view('click', { target: scope.target, x: 75, y: 220 })), {});
    await until(() => host.stream.find(item => item.title === 'Scrolled'));
    const other = await request(action('annotationhit', 6, { x: 50, y: 120, pin: 7 }));
    assert.equal(other.view.annotation.hit.id, 'lower');
    const multi = action('annotationcapture', 7, { pins: [7, 1] });
    const scrolled = (await request(multi)).view.annotation.capture;
    assert.deepEqual(scrolled.scroll, [0, 2500]);
    assert.deepEqual(scrolled.marks.map(mark => mark.bounds), [[0, 100, 100, 40], [0, -2500, 200, 100]]);
    assert.equal('crops' in scrolled, false);
    assert.deepEqual(await request(multi, true), { view: { annotation: { id: 7, revision: scope.revision } } });
    const original = (await request(multi)).view.annotation.capture;
    assert.deepEqual(await host.request(view('click', { target: scope.target, x: 200, y: 220 })), {});
    await until(() => host.stream.find(item => item.title === 'Replaced'));
    const replacement = await request(action('annotationhit', 8, { x: 50, y: 120, pin: 7 }));
    assert.deepEqual(replacement.view.annotation.hit, other.view.annotation.hit);
    assert.deepEqual(await request(multi, true), { view: { annotation: { id: 7 } } });
    assert.deepEqual((await request(multi)).view.annotation.capture.marks, original.marks);
    assert.deepEqual(await host.request(view('click', { target: scope.target, x: 50, y: 120 })), {});
    await until(() => host.stream.find(item => item.title === 'Removed'));
    assert.deepEqual(await request(multi, true), { view: { annotation: { id: 7 } } });
    assert.deepEqual(await request(multi), { view: { annotation: { id: 7, revision: scope.revision, failed_pin: 7 } } });
    assert.deepEqual(await host.request(view('click', { target: scope.target, x: 50, y: 50 })), {});
    await until(() => host.stream.find(item => item.title === 'Changed'));
    assert.deepEqual(await request(capture, true), failure);
    await host.close();
  } finally {
    await cleanup();
    await new Promise(resolve => server.close(resolve));
  }
});

test('Host reflow follows exact DOM nodes across rapid resize without transferring pins across owners', { timeout: 20_000 }, async t => {
  const { root, start, cleanup } = await fixture(t);
  const server = createServer((_req, res) => {
    res.setHeader('Content-Type', 'text/html');
    res.end(`<!doctype html><title>Reflow</title>
      <style>button {position:absolute;left:10vw;width:80px;height:30px}
        #moving {top:20vh} #replaced {top:5px} #deleted {top:40px}</style>
      <button id="moving">Move</button><button id="replaced">Replace</button><button id="deleted">Delete</button>
      <script>addEventListener('resize', () => {
        if (innerWidth < 500) {
          const old = document.querySelector('#replaced');
          old.replaceWith(old.cloneNode(true));
          document.querySelector('#deleted')?.remove();
        }
      });</script>`);
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  const url = `http://127.0.0.1:${server.address().port}/`;
  const owner = 'cf452569-37d3-473b-abf8-741db2d121c5';
  const stranger = 'b51379d2-5dd1-4634-a79e-b62c2df5426b';
  try {
    const host = start('--host', join(root, 'reflow-profile'));
    assert.deepEqual(await host.next(), { ready: true });
    assert.deepEqual(await host.request(view('initialnavigate', { url })), {});
    const stream = async (captureId, width, height) => {
      assert.deepEqual(await host.request(view('stream', { captureId, width, height })), {});
    };
    const frame = captureId => until(() => host.stream.find(item =>
      item.captureId === captureId && item.title === 'Reflow' && item.annotation_revision));
    await stream(10, 640, 400);
    const first = await frame(10);
    const { target, annotation_revision: revision } = first;
    const request = (op, id, fields, captureId, verify = false, pinOwner = owner) => host.request({
      annotation: { action: { op, id, target, revision, ...fields }, verify, captureId, owner: pinOwner },
    });
    const picked = [];
    for (const [pin, y] of [[1, 90], [2, 15], [3, 50]]) {
      const { view: hit } = await request('annotationhit', pin, { x: 70, y, pin }, 10);
      assert.ok(hit.annotation.hit);
      picked.push(hit.annotation.id);
    }
    const captures = { pins: [1] };
    const reflow = { pins: [1, 2, 3], hits: picked };
    assert.ok((await request('annotationcapture', 4, captures, 10)).view.annotation.capture);
    await stream(11, 550, 350);
    await stream(12, 400, 300);
    const resized = await frame(12);
    assert.equal(resized.target, target);
    assert.equal(resized.annotation_revision, revision);
    assert.deepEqual(await request('annotationreflow', 5, reflow, 10), failure);
    assert.deepEqual(await request('annotationcapture', 4, captures, 12, true), { view: { annotation: { id: 4 } } });
    assert.deepEqual(await request('annotationreflow', 5, reflow, 12, false, stranger), { view: { annotation: { id: 5 } } });
    assert.deepEqual(await request('annotationreflow', 5, reflow, 12), {
      view: { annotation: { id: 5, revision, reflow: [[40, 60, 80, 30], null, null] } },
    });
    const after = await request('annotationcapture', 6, captures, 12);
    assert.deepEqual(after.view.annotation.capture.marks[0].bounds, [40, 60, 80, 30]);
    await stream(13, 620, 420);
    await frame(13);
    assert.deepEqual(await request('annotationreflow', 7, reflow, 13), {
      view: { annotation: { id: 7, revision, reflow: [[62, 84, 80, 30], null, null] } },
    });
    // Reusing a small request ID under a new owner cannot recover the previous owner's node.
    const newHit = await request('annotationhit', 1, { x: 70, y: 15, pin: 1 }, 13, false, stranger);
    assert.equal(newHit.view.annotation.hit.id, 'replaced');
    const sameId = { pins: [1], hits: [1] };
    assert.deepEqual(await request('annotationreflow', 7, sameId, 13), { view: { annotation: { id: 7 } } });
    assert.deepEqual(await request('annotationreflow', 7, sameId, 13, false, stranger), {
      view: { annotation: { id: 7, revision, reflow: [[62, 5, 80, 30]] } },
    });
    assert.deepEqual(await host.request(view('navigate', { target, url: `${url}new` })), {});
    await until(() => host.stream.find(item => item.captureId === 13 && item.target !== target));
    assert.deepEqual(await request('annotationreflow', 8, reflow, 13), failure);
    await host.close();
  } finally {
    await cleanup();
    await new Promise(resolve => server.close(resolve));
  }
});

test('Host observations keep the live viewport and only screenshot the sanitized projection', { timeout: 20_000 }, async t => {
  const { root, start, cleanup } = await fixture(t);
  const server = createServer((req, res) => {
    res.setHeader('Content-Type', 'text/html');
    res.end(`<!doctype html><title>${req.url === '/private' ? 'Private' : 'Public'}</title>
      <main style="color:green">Visible introduction</main><p style="display:none">Hidden marker</p>
      <svg width="200" height="120"><rect width="200" height="120" fill="magenta"/></svg>
      ${req.url === '/private' ? '<input type="password" value="not exported"><p>Mirrored private marker</p>' : ''}`);
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  const url = `http://127.0.0.1:${server.address().port}`;
  try {
    const host = start('--host', join(root, 'observation-profile'));
    assert.deepEqual(await host.next(), { ready: true });
    assert.deepEqual(await host.request(view('initialnavigate', { url })), {});
    const read = title => until(async () => {
      const frame = (await host.request(view('probe', { width: 1024, height: 768 }))).view;
      return frame?.title === title && frame;
    });
    const initial = await read('Public');
    const { view: frame } = await host.request(view('frame', { width: 640, height: 480, captureId: 1 }));
    assert.equal(initial.target, frame.target);
    const observe = (request, target = frame.target) => host.request({ observe: { target, request } });
    assert.deepEqual(await host.request(view('observe', { target: frame.target, request: { kind: 'dom' } })), failure);
    assert.deepEqual(await observe({ kind: 'text', text: 'not allowed' }), failure);
    assert.deepEqual(await observe({ kind: 'css', selector: 'input[value]' }), failure);
    const dom = (await observe({ kind: 'dom', selector: 'main' })).view.result.data;
    assert.match(dom[0].html, /Visible introduction/);
    const styles = (await observe({ kind: 'css', selector: 'main' })).view.result.data;
    assert.equal(styles.color, 'rgb(0, 128, 0)');
    const projected = (await observe({ kind: 'screenshot' })).view.result;
    assert.deepEqual(jpegSize(projected.jpeg), [640, 480]);
    assert.notEqual(projected.jpeg, frame.jpeg);
    const same = await read('Public');
    assert.deepEqual([same.target, same.width, same.height], [frame.target, 640, 480]);
    assert.deepEqual(await host.request(view('navigate', { target: frame.target, url: `${url}/private` })), {});
    const next = await read('Private');
    assert.deepEqual(await observe({ kind: 'dom' }), failure);
    const sanitized = (await observe({ kind: 'dom' }, next.target)).view.result.data;
    assert.ok(!JSON.stringify(sanitized).includes('Mirrored private marker'));
    assert.ok(!JSON.stringify(sanitized).includes('not exported'));
    await host.close();
  } finally {
    await cleanup();
    await new Promise(resolve => server.close(resolve));
  }
});

test('host worker persists a dedicated login profile and carries actual multi-chunk JPEGs over RTC', { timeout: 45_000 }, async t => {
  const { root, start, cleanup } = await fixture(t);
  let cookieWhileRunning;
  let cookieAfterRestart;
  const server = createServer((req, res) => {
    if (req.url === '/check') cookieAfterRestart = req.headers.cookie;
    if (req.url === '/race') {
      cookieWhileRunning = req.headers.cookie;
      res.setHeader('Content-Type', 'text/html');
      return res.end(`<!doctype html><title>Document B</title>
        <input autofocus oninput="document.title='stale text dispatched'">
        <button style="position:absolute;left:20px;top:50px" onclick="document.title='stale click dispatched'">Trap</button>
        <button style="position:absolute;left:20px;top:100px" onclick="location.hash='next';document.title='Same document C'">Next</button>`);
    }
    if (req.url === '/seed') res.setHeader('Set-Cookie', 'test-login=private; HttpOnly; Max-Age=600; Path=/');
    res.setHeader('Content-Type', 'text/html');
    res.end(`<!doctype html><title>Loading</title><style>body{margin:0}input{caret-color:transparent;outline:none}</style>
      <input style="position:absolute;top:12px;left:12px" oninput="document.title=this.value; this.remove()">
      <canvas width="640" height="400"></canvas><script>
        // Visited content cannot supply the worker's RTC implementation.
        globalThis.ddgRtc = { offer() { throw Error('fixture secret'); } };
        globalThis.RTCPeerConnection = undefined;
        const seed = ${req.url === '/seed'};
        if (seed) localStorage.setItem('persisted', 'yes');
        const ctx = document.querySelector('canvas').getContext('2d');
        const pixels = ctx.createImageData(640, 400);
        let n = 7;
        for (let i = 0; i < pixels.data.length; i += 4) {
          n = (Math.imul(n, 1664525) + 1013904223) >>> 0;
          pixels.data.set([n >>> 24, n >>> 16, n >>> 8, 255], i);
        }
        ctx.putImageData(pixels, 0, 0);
        document.title = seed ? 'Seeded' : localStorage.getItem('persisted') === 'yes' ? 'Profile survived' : 'Missing profile state';
      </script>`);
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  const url = `http://127.0.0.1:${server.address().port}`;
  const profile = join(root, 'explicit-profile');
  try {
    const host = start('--host', profile);
    assert.deepEqual(await host.next(), { ready: true });
    host.send('{"view":{"op":"initialnavigate","url":"' + url + '/seed"}}\n' +
      '{"view":{"op":"probe","width":1,"height":400}}\n');
    assert.deepEqual(await host.next(), {});
    assert.deepEqual(await host.next(), failure);
    const initial = await until(async () => {
      const { view: frame } = await host.request(view('probe', { ...size, captureId: 1 }));
      return frame?.title === 'Seeded' && frame;
    });
    assert.equal(initial.jpeg, '');
    assert.equal(initial.captureId, 1);
    const target = initial.target;
    assert.deepEqual(await host.request(view('click', { target, x: 50, y: 20 })), {});
    assert.deepEqual(await host.request(view('text', { target, text: '타이핑' })), {});
    assert.equal((await host.request(view('probe', size))).view.title, '타이핑');

    const inline = await host.request(view('frame', { ...size, captureId: 2 }));
    assert.ok(inline.view.jpeg.length > 32_768);
    assert.deepEqual(await host.request(view('navigate', { target, url: `http://user:private@127.0.0.1:${server.address().port}` })), failure);
    assert.deepEqual(await host.request(view('text', { target: 'unknown', text: 'private' })), failure);
    assert.deepEqual(await host.request({ method: 'Runtime.evaluate', expression: 'fixture secret' }), failure);
    assert.deepEqual(await host.request(view('agentrequest', { target, request: { kind: 'screenshot' } })), failure);
    assert.deepEqual(await host.request(view('frame', { ...size, captureId: 0 })), failure);
    host.send('x'.repeat(70_000) + '\n{bad\n' + JSON.stringify(view('probe', size)) + '\n');
    assert.deepEqual(await host.next(), failure);
    assert.deepEqual(await host.next(), failure);
    assert.equal((await host.next()).view.target, target);
    assert.ok(!(await readdir(profile)).includes('DevToolsActivePort'));

    const receiver = start('--receiver');
    assert.deepEqual(await receiver.next(), { ready: true });
    const { sdp: offer } = await host.request({ rtc: 'offer' });
    assert.match(offer, /m=application/);
    assert.match(offer, /^a=candidate:.* typ host\b/m);
    assert.doesNotMatch(offer, / typ (srflx|relay)\b/);
    const connecting = await host.request(view('frame', { ...size, captureId: 3 }));
    assert.ok(connecting.view.jpeg);
    const { sdp: answer } = await receiver.request({ rtc: 'accept', sdp: offer });
    assert.match(answer, /^a=candidate:.* typ host\b/m);
    assert.deepEqual(await host.request({ rtc: 'answer', sdp: answer }), {});
    let id = 3;
    const remote = await until(async () => {
      const result = await host.request(view('frame', { ...size, captureId: ++id }));
      return result.rtc && result;
    });
    assert.equal(remote.view.jpeg, '');
    assert.equal(remote.view.target, target);
    assert.equal(remote.view.captureId, id);
    const jpeg = (await receiver.request({ rtc: 'read', captureId: id })).jpeg;
    assert.ok(jpeg === connecting.view.jpeg, 'RTC reassembled the same static JPEG byte for byte');
    assert.ok(jpeg.length > 32_768 && Buffer.from(jpeg, 'base64').subarray(-2).equals(Buffer.from([0xff, 0xd9])));
    const started = performance.now();
    assert.deepEqual(await receiver.request({ rtc: 'read', captureId: id + 1 }), failure);
    assert.ok(performance.now() - started < 1000);
    assert.deepEqual(await receiver.request({ rtc: 'read', captureId: id }), failure);
    const probe = await host.request(view('probe', { ...size, captureId: ++id }));
    assert.equal(probe.rtc, undefined);
    assert.equal(probe.view.jpeg, '');
    assert.deepEqual(await host.request({ rtc: 'stop' }), {});
    assert.deepEqual(await host.request({ rtc: 'answer', sdp: answer }), failure);
    const stopped = await host.request(view('frame', { ...size, captureId: ++id }));
    assert.equal(stopped.rtc, undefined);
    assert.ok(stopped.view.jpeg === jpeg, 'Post-stop pixels were carried inline');
    assert.deepEqual(await receiver.request({ rtc: 'read', captureId: id }), failure);
    await receiver.close();

    assert.deepEqual(await host.request(view('navigate', { target, url: `${url}/race` })), {});
    const probeFor = title => until(async () => {
      const { view: frame } = await host.request(view('probe', size));
      return frame?.title === title && frame;
    });
    const next = await probeFor('Document B');
    assert.equal(cookieWhileRunning, 'test-login=private');
    async function staleInput(stale, current) {
      assert.notEqual(stale, current.target);
      assert.deepEqual(await host.request(view('text', { target: stale, text: 'should not be applied' })), failure);
      assert.deepEqual(await host.request(view('click', { target: stale, x: 35, y: 59 })), failure);
      assert.equal((await host.request(view('probe', size))).view.title, current.title);
    }
    await staleInput(target, next);
    assert.deepEqual(await host.request(view('click', { target: next.target, x: 35, y: 110 })), {});
    await staleInput(next.target, await probeFor('Same document C'));
    await host.close();
    assert.deepEqual(await readdir(root), ['explicit-profile']);
    const prefs = JSON.parse(await readFile(join(profile, 'Default', 'Preferences'), 'utf8'));
    assert.equal(prefs.credentials_enable_service, false);
    assert.equal(prefs.profile.password_manager_enabled, false);
    assert.equal(prefs.history.saving_disabled, true);

    const reopened = start('--host', profile);
    assert.deepEqual(await reopened.next(), { ready: true });
    assert.deepEqual(await reopened.request(view('initialnavigate', { url: `${url}/check` })), {});
    await until(async () => (await reopened.request(view('probe', size))).view?.title === 'Profile survived');
    // macOS workers outside a desktop login may not have Chrome Safe Storage access.
    if (process.platform !== 'darwin' || process.env.DDG_TEST_MACOS_HOST_COOKIE === '1') {
      assert.equal(cookieAfterRestart, 'test-login=private');
    }
    await reopened.close();
  } finally {
    await cleanup();
    await new Promise(resolve => server.close(resolve));
  }
});

test('startup failures reveal neither profile paths nor Chrome errors', { timeout: 15_000 }, async t => {
  const { root, start, cleanup } = await fixture(t);
  try {
    const existing = join(root, 'existing-secret');
    await mkdir(existing, { mode: 0o700 });
    const alias = join(root, 'alias');
    await symlink(existing, alias);
    for (const args of [['--host', alias], ['--host', 'relative-secret'], ['--receiver', existing]]) {
      const process = start(...args);
      assert.deepEqual(await process.next(), failure);
      await process.close(1);
    }
    assert.deepEqual(await readdir(existing), []);
  } finally { await cleanup(); }
});
