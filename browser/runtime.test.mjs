import assert from 'node:assert/strict';
import childProcess from 'node:child_process';
import { copyFile, mkdir, mkdtemp, readdir, realpath, rm, symlink, writeFile } from 'node:fs/promises';
import { EventEmitter } from 'node:events';
import { syncBuiltinESMExports } from 'node:module';
import { tmpdir, userInfo } from 'node:os';
import { join } from 'node:path';
import { PassThrough, Writable } from 'node:stream';
import test from 'node:test';
import { controlLines, launchChrome, launchChromePool } from './runtime.mjs';

test('control lines keep split frames, clamp the changed limit, and recover at a newline', () => {
  const records = [];
  let limit = 9;
  const parse = controlLines(() => limit, line => { records.push(line); limit = 3; });
  parse('boot');
  parse('strap\nlong');
  parse('-frame\nok\n');
  assert.deepEqual(records, ['bootstrap', 'ok']);
  const stop = controlLines(() => 2, () => assert.fail('read after overflow'), () => false);
  stop('bad\nok\n');
});

test('only a dedicated macOS Chrome profile uses the OS account home', async t => {
  const root = await realpath(await mkdtemp(join(tmpdir(), 'ddg-launch-env-test-')));
  const previousHome = process.env.HOME;
  const intercepted = new Error('Intercepted Chrome spawn');
  const spawn = t.mock.method(childProcess, 'spawn', () => { throw intercepted; });
  syncBuiltinESMExports();
  try {
    process.env.HOME = join(root, 'untrusted-home');
    for (const profileDir of [join(root, 'persistent'), undefined]) {
      await assert.rejects(launchChrome({ profileDir }), error => error === intercepted);
      const [, args, { cwd, env }] = spawn.mock.calls.at(-1).arguments;
      if (profileDir !== undefined) assert.equal(cwd, profileDir);
      assert.ok(args.includes(`--user-data-dir=${cwd}`));
      assert.deepEqual(env, {
        PATH: '/usr/bin:/bin',
        HOME: process.platform === 'darwin' && profileDir !== undefined ? userInfo().homedir : cwd,
        TMPDIR: cwd, XDG_CONFIG_HOME: cwd, XDG_CACHE_HOME: cwd,
      });
    }
  } finally {
    if (previousHome === undefined) delete process.env.HOME;
    else process.env.HOME = previousHome;
    spawn.mock.restore();
    syncBuiltinESMExports();
    await rm(root, { recursive: true, force: true });
  }
});

test('only the Linux embedded worker uses a regular adjacent Chromium executable', async t => {
  const root = await realpath(await mkdtemp(join(tmpdir(), 'ddg-bundle-test-')));
  const platform = Object.getOwnPropertyDescriptor(process, 'platform');
  const marker = process.env.DDG_HOST_BROWSER_EMBEDDED;
  const intercepted = new Error('Intercepted Chrome spawn');
  const spawn = t.mock.method(childProcess, 'spawn', () => { throw intercepted; });
  syncBuiltinESMExports();
  try {
    Object.defineProperty(process, 'platform', { ...platform, value: 'linux' });
    const runtime = join(root, 'runtime.mjs');
    await copyFile(new URL('./runtime.mjs', import.meta.url), runtime);
    const { launchChrome } = await import(runtime);
    const directory = join(root, 'chromium');
    process.env.DDG_HOST_BROWSER_EMBEDDED = '1';
    await assert.rejects(launchChrome(), /Invalid bundled Chromium path/);
    const other = join(root, 'other');
    await mkdir(other);
    await writeFile(join(other, 'chromium'), '', { mode: 0o700 });
    await symlink(other, directory);
    await assert.rejects(launchChrome(), /Invalid bundled Chromium path/);
    await rm(directory);
    await mkdir(directory);
    await assert.rejects(launchChrome(), /Invalid bundled Chromium path/);
    const executable = join(directory, 'chromium');
    await symlink(join(other, 'chromium'), executable);
    await assert.rejects(launchChrome(), /Invalid bundled Chromium path/);
    await rm(executable);
    await writeFile(executable, '', { mode: 0o700 });
    await assert.rejects(launchChrome(), error => error === intercepted);
    assert.equal(spawn.mock.callCount(), 1);
    assert.equal(spawn.mock.calls[0].arguments[0], executable);
    delete process.env.DDG_HOST_BROWSER_EMBEDDED;
    await assert.rejects(launchChrome(), error => error === intercepted || /not found/.test(error.message));
    assert.ok(spawn.mock.calls.slice(1).every(call => call.arguments[0] !== executable));
  } finally {
    Object.defineProperty(process, 'platform', platform);
    if (marker === undefined) delete process.env.DDG_HOST_BROWSER_EMBEDDED;
    else process.env.DDG_HOST_BROWSER_EMBEDDED = marker;
    spawn.mock.restore();
    syncBuiltinESMExports();
    await rm(root, { recursive: true, force: true });
  }
});

test('pool separates launch, root CDP setup, context creation and post-start disconnect failures', async t => {
  let failure, fake;
  const spawn = t.mock.method(childProcess, 'spawn', (_executable, _args, options) => {
    assert.equal(options.stdio[2], 'ignore', 'Chrome stderr must stay private');
    fake = Object.assign(new EventEmitter(), { pid: 123 });
    const reader = new PassThrough();
    fake.stdio = [null, null, null, new Writable({ write(chunk, _encoding, done) {
      const { method, id } = JSON.parse(chunk.toString().slice(0, -1));
      queueMicrotask(() => {
        if (method === 'Browser.close' || (failure === 'exit' && method === 'Browser.getVersion')) {
          fake.emit('exit', 127, null);
        } else {
          const body = failure === method ? { error: { code: -32001, message: 'secret-path' } } : { result: {} };
          reader.write(JSON.stringify({ id, ...body }) + '\0');
        }
      });
      done();
    } }), reader];
    return fake;
  });
  syncBuiltinESMExports();
  try {
    failure = 'exit';
    await assert.rejects(launchChromePool(), { message: 'CHROME_LAUNCH_FAILED' });
    failure = 'Target.setDiscoverTargets';
    await assert.rejects(launchChromePool(), { message: 'CDP_ATTACH_FAILED' });
    failure = 'Target.createBrowserContext';
    const pool = await launchChromePool();
    try {
      await assert.rejects(pool.open(), { message: 'CONTEXT_CREATE_FAILED' });
      fake.emit('exit', null, 'SIGTERM');
      await pool.disconnected;
      await assert.rejects(pool.open(), { message: 'CHROME_DISCONNECTED' });
    } finally { await pool.close(); }
  } finally {
    spawn.mock.restore();
    syncBuiltinESMExports();
  }
});

test('real headless Chrome serves browser and page CDP over a private pipe and cleans up', { timeout: 40_000 }, async () => {
  const root = await mkdtemp(join(tmpdir(), 'ddg-runtime-test-'));
  const previousTmpdir = process.env.TMPDIR;
  let chrome;
  try {
    process.env.TMPDIR = root;
    chrome = await launchChrome();
    const { send, close } = chrome;
    assert.equal(chrome.connected, true);
    const [profile] = await readdir(root);
    assert.match(profile, /^ddg-chrome-/);

    const [{ product, userAgent, protocolVersion }, { targetId }] = await Promise.all([
      send('Browser.getVersion'), send('Target.createTarget', { url: 'about:blank' }),
    ]);
    assert.match(product, /Chrome\//);
    assert.match(userAgent, /HeadlessChrome\//);
    assert.match(protocolVersion, /^\d+\.\d+$/);
    const { targetInfos } = await send('Target.getTargets');
    assert.ok(targetInfos.some(target => target.targetId === targetId && target.type === 'page'));
    const { sessionId } = await send('Target.attachToTarget', { targetId, flatten: true });
    assert.ok(sessionId);
    await send('Page.enable', {}, sessionId);
    await send('Emulation.setDeviceMetricsOverride', {
      width: 320, height: 240, deviceScaleFactor: 1, mobile: false,
    }, sessionId);

    // Test-only data URL; this does not exercise or change the routing policy.
    const url = 'data:text/html;charset=utf-8,' + encodeURIComponent(`<!doctype html>
      <title>Comment fixture</title>
      <style>#note { position: absolute; left: 32px; top: 24px; width: 120px; height: 48px; background: #ffd870; }</style>
      <div id="note">페이지 🌍</div>`);
    const navigation = await send('Page.navigate', { url }, sessionId);
    assert.equal(navigation.errorText, undefined);
    assert.ok(navigation.frameId && navigation.loaderId);

    const { result, exceptionDetails } = await send('Runtime.evaluate', {
      expression: `(async () => {
        if (document.readyState === 'loading') {
          await new Promise(resolve => document.addEventListener('DOMContentLoaded', resolve, { once: true }));
        }
        const element = document.elementFromPoint(64, 48);
        const { x, y, width, height } = element.getBoundingClientRect();
        return { url: location.href, html: element.outerHTML, x, y, width, height };
      })()`,
      awaitPromise: true,
      returnByValue: true,
    }, sessionId);
    assert.equal(exceptionDetails, undefined);
    const { url: loadedUrl, html, ...bounds } = result.value;
    assert.equal(loadedUrl, url);
    assert.equal(html, '<div id="note">페이지 🌍</div>');
    assert.deepEqual(bounds, { x: 32, y: 24, width: 120, height: 48 });

    const { data } = await send('Page.captureScreenshot', {
      format: 'png', clip: { ...bounds, scale: 1 },
    }, sessionId);
    const png = Buffer.from(data, 'base64');
    assert.equal(png.subarray(0, 8).toString('hex'), '89504e470d0a1a0a');
    assert.equal(png.toString('ascii', 12, 16), 'IHDR');
    assert.equal(png.readUInt32BE(16), bounds.width);
    assert.equal(png.readUInt32BE(20), bounds.height);
    assert.ok(!(await readdir(join(root, profile))).includes('DevToolsActivePort'));
    await assert.rejects(send('Runtime.notAMethod', {}, sessionId), { code: -32601 });

    const waiting = { expression: 'new Promise(() => {})', awaitPromise: true };
    await assert.rejects(send('Runtime.evaluate', waiting, sessionId), /CDP Runtime.evaluate timed out/);
    assert.equal((await send('Browser.getVersion')).product, product);

    const pending = assert.rejects(send('Runtime.evaluate', waiting, sessionId), /closing/);
    const closing = close();
    assert.equal(chrome.connected, false);
    await Promise.all([pending, closing, close(), chrome.disconnected]);
    await assert.rejects(send('Browser.getVersion'), /clos|exit/i);
    assert.deepEqual(await readdir(root), []);
  } finally {
    if (previousTmpdir === undefined) delete process.env.TMPDIR;
    else process.env.TMPDIR = previousTmpdir;
    // Do not remove a live browser's profile if shutdown fails.
    await chrome?.close();
    await rm(root, { recursive: true, force: true });
  }
});
