import assert from 'node:assert/strict';
import { once } from 'node:events';
import { mkdtemp, readdir, rm } from 'node:fs/promises';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { launchChrome } from './runtime.mjs';

function fixture(req, res) {
  const { pathname, searchParams } = new URL(req.url, 'http://127.0.0.1');
  if (pathname === '/worker.js') {
    res.setHeader('Content-Type', 'text/javascript');
    res.end(`
      self.addEventListener('activate', event => event.waitUntil(self.clients.claim()));
      self.addEventListener('fetch', event => {
        if (new URL(event.request.url).pathname === '/probe') {
          event.respondWith(new Response(${JSON.stringify(searchParams.get('owner'))}));
        }
      });`);
  } else if (pathname === '/probe') {
    res.end('network');
  } else {
    res.setHeader('Content-Type', 'text/html');
    res.end('<!doctype html><title>Storage isolation fixture</title>');
  }
}

async function openFixture(chrome, url) {
  const { product, userAgent } = await chrome.send('Browser.getVersion');
  assert.match(product, /Chrome\//);
  assert.match(userAgent, /HeadlessChrome\//);
  const { targetId } = await chrome.send('Target.createTarget', { url: 'about:blank' });
  const { sessionId } = await chrome.send('Target.attachToTarget', { targetId, flatten: true });
  const { errorText } = await chrome.send('Page.navigate', { url }, sessionId);
  assert.equal(errorText, undefined);

  return async expression => {
    const { result, exceptionDetails } = await chrome.send('Runtime.evaluate', {
      expression, awaitPromise: true, returnByValue: true,
    }, sessionId);
    assert.equal(exceptionDetails, undefined, result.description);
    return result.value;
  };
}

const readState = `(async () => ({
  origin: location.origin,
  cookie: document.cookie,
  local: localStorage.getItem('owner'),
  workers: (await navigator.serviceWorker.getRegistrations()).map(r => r.active?.scriptURL),
  probe: await (await fetch('/probe')).text(),
}))()`;

function writeState(owner) {
  return `(async () => {
    const owner = ${JSON.stringify(owner)};
    document.cookie = 'owner=' + owner + '; Path=/';
    localStorage.setItem('owner', owner);
    const workers = navigator.serviceWorker;
    await workers.register('/worker.js?owner=' + owner);
    if (!workers.controller) {
      await new Promise(resolve => workers.addEventListener('controllerchange', resolve, { once: true }));
    }
  })()`;
}

test('two real headless Chrome profiles isolate cookies, localStorage and service workers at the same origin', { timeout: 40_000 }, async () => {
  const root = await mkdtemp(join(tmpdir(), 'ddg-isolation-test-'));
  const previousTmpdir = process.env.TMPDIR;
  const server = createServer(fixture);
  let first;
  let second;
  try {
    const listening = once(server, 'listening');
    server.listen(0, '127.0.0.1');
    await listening;
    const origin = `http://127.0.0.1:${server.address().port}`;
    process.env.TMPDIR = root;
    first = await launchChrome();
    const [firstProfile] = await readdir(root);
    assert.match(firstProfile, /^ddg-chrome-/);
    second = await launchChrome();
    const profiles = await readdir(root);
    assert.equal(profiles.length, 2);
    assert.ok(profiles.includes(firstProfile));
    for (const profile of profiles) assert.match(profile, /^ddg-chrome-/);

    const a = await openFixture(first, origin);
    const b = await openFixture(second, origin);
    const empty = { origin, cookie: '', local: null, workers: [], probe: 'network' };
    const state = owner => ({
      origin, cookie: `owner=${owner}`, local: owner,
      workers: [`${origin}/worker.js?owner=${owner}`], probe: owner,
    });

    assert.deepEqual(await a(readState), empty);
    await a(writeState('a'));
    assert.deepEqual(await a(readState), state('a'));
    assert.deepEqual(await b(readState), empty);
    await b(writeState('b'));
    assert.deepEqual(await b(readState), state('b'));
    assert.deepEqual(await a(readState), state('a'));

    await Promise.all([first.close(), second.close()]);
    assert.deepEqual(await readdir(root), []);
  } finally {
    if (previousTmpdir === undefined) delete process.env.TMPDIR;
    else process.env.TMPDIR = previousTmpdir;
    try {
      await Promise.all([first?.close(), second?.close()]);
      await rm(root, { recursive: true, force: true });
    } finally {
      await new Promise(resolve => {
        server.close(resolve);
        server.closeAllConnections();
      });
    }
  }
});
