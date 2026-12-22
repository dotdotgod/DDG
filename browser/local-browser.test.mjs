import assert from 'node:assert/strict';
import { once } from 'node:events';
import { mkdtemp, readdir, rm } from 'node:fs/promises';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { PassThrough } from 'node:stream';
import test from 'node:test';
import { setTimeout as delay } from 'node:timers/promises';
import { runLocalBrowser } from './local-browser.mjs';

for (const shutdown of ['stdin EOF', 'last page close', 'Chrome disconnect']) {
  test('local headless Chrome cleans its ephemeral profile on ' + shutdown, { timeout: 25_000 }, async () => {
    const root = await mkdtemp(join(tmpdir(), 'ddg-local-test-'));
    const previousTmpdir = process.env.TMPDIR;
    process.env.TMPDIR = root;
    const input = new PassThrough();
    try {
      await runLocalBrowser(input, { headless: true, afterLaunch: async ({ send }) => {
        const { userAgent } = await send('Browser.getVersion');
        assert.match(userAgent, /HeadlessChrome/);
        const [profile] = await readdir(root);
        assert.match(profile, /^ddg-chrome-/);
        const { targetInfos } = await send('Target.getTargets');
        const first = targetInfos.find(target => target.type === 'page').targetId;
        const { targetId: second } = await send('Target.createTarget', { url: 'about:blank' });
        await send('Target.closeTarget', { targetId: first });
        const remaining = await send('Target.getTargets');
        assert.ok(remaining.targetInfos.some(target => target.targetId === second));
        if (shutdown === 'last page close') await send('Target.closeTarget', { targetId: second });
        else if (shutdown === 'Chrome disconnect') await send('Browser.close');
        else input.end();
      } });
      assert.deepEqual(await readdir(root), []);
      assert.equal(input.readableEnded, shutdown === 'stdin EOF');
    } finally {
      input.destroy();
      if (previousTmpdir === undefined) delete process.env.TMPDIR;
      else process.env.TMPDIR = previousTmpdir;
      await rm(root, { recursive: true, force: true });
    }
  });
}

async function page(send, targetId) {
  const { sessionId } = await send('Target.attachToTarget', { targetId, flatten: true });
  const cdp = (method, params) => send(method, params, sessionId);
  async function evaluate(expression) {
    const { result, exceptionDetails } = await cdp('Runtime.evaluate', { expression, returnByValue: true });
    assert.equal(exceptionDetails, undefined, result.description);
    return result.value;
  }
  async function click(selector) {
    const point = await evaluate(`(() => {
      const el = document.querySelector(${JSON.stringify(selector)});
      el.scrollIntoView({ block: 'nearest' });
      const { x, y, width, height } = el.getBoundingClientRect();
      return { x: x + width / 2, y: y + height / 2 };
    })()`);
    for (const type of ['mouseMoved', 'mousePressed', 'mouseReleased']) {
      await cdp('Input.dispatchMouseEvent', { ...point, type, button: 'left', clickCount: 1 });
    }
  }
  return { cdp, evaluate, click };
}

async function waitFor(check, description) {
  for (let i = 0; i < 50; i++) {
    const value = await check();
    if (value) return value;
    await delay(100);
  }
  assert.fail(`Timed out waiting for ${description}`);
}

test('ordinary HTTP navigation in the initial tab does not install the address entry on the page', { timeout: 25_000 }, async t => {
  const server = createServer((_req, res) => {
    res.writeHead(200, { 'Content-Type': 'text/html; charset=utf-8' }).end(`<!doctype html>
      <h1>Ordinary page</h1><input id="dev-url" value="http://localhost:1234/">
      <button id="open-dev">Open</button>`);
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  t.after(() => { server.closeAllConnections(); return new Promise(resolve => server.close(resolve)); });
  const url = `http://127.0.0.1:${server.address().port}/ordinary`;
  const input = new PassThrough();
  try {
    await runLocalBrowser(input, { headless: true,
      afterLaunch: async ({ send }) => {
        const pages = async () => (await send('Target.getTargets')).targetInfos.filter(target => target.type === 'page');
        const [initial] = await pages();
        const tab = await page(send, initial.targetId);
        const nav = await tab.cdp('Page.navigate', { url });
        assert.equal(nav.errorText, undefined);
        await waitFor(() => tab.evaluate(`document.querySelector('h1')?.textContent === 'Ordinary page'`), 'the HTTP page');
        await tab.click('#open-dev');
        await delay(350);
        assert.deepEqual((await pages()).map(({ targetId }) => targetId), [initial.targetId]);
        assert.equal(await tab.evaluate('location.href'), url);
        assert.equal(await tab.evaluate(`document.querySelector('#entry-status')`), null);
        input.end();
      },
    });
  } finally {
    input.destroy();
  }
});

test('local Chrome opens the requested URL directly after trusted entry input', { timeout: 30_000 }, async t => {
  const requests = [];
  const server = createServer((req, res) => {
    requests.push(req.url);
    res.writeHead(200, { 'Content-Type': 'text/html; charset=utf-8' }).end(`<!doctype html>
      <main>Local fixture</main>`);
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  t.after(() => { server.closeAllConnections(); return new Promise(resolve => server.close(resolve)); });
  const url = new URL(`http://127.0.0.1:${server.address().port}/some/dev?view=wide#sample`);
  const input = new PassThrough();
  t.after(() => input.destroy());
  await runLocalBrowser(input, {
    headless: true,
    afterLaunch: async ({ send }) => {
      const pages = async () => (await send('Target.getTargets')).targetInfos.filter(target => target.type === 'page');
      const [initial] = await pages();
      const entry = await page(send, initial.targetId);
      const setUrl = value => entry.evaluate(`document.querySelector('#dev-url').value = ${JSON.stringify(value)}`);
      assert.equal(await entry.evaluate('location.href'), 'about:blank');
      assert.equal(await entry.evaluate(`document.querySelector('meta[http-equiv="Content-Security-Policy"]').content`),
        "default-src 'none'; form-action 'none'; base-uri 'none'");
      await setUrl(url.href);
      await entry.evaluate(`document.querySelector('#open-dev').click(); document.querySelector('form').requestSubmit()`);
      await delay(350);
      assert.deepEqual((await pages()).map(target => target.targetId), [initial.targetId]);
      assert.deepEqual(requests, []);

      await setUrl(url.href.replace('127.0.0.1', 'user@127.0.0.1'));
      await entry.click('#open-dev');
      await waitFor(() => entry.evaluate(`!document.querySelector('#open-dev').disabled`), 'URL rejection');
      assert.deepEqual(requests, []);
      await setUrl(url.href);
      await entry.click('#open-dev');

      await waitFor(() => entry.evaluate('document.querySelector("main")?.textContent === "Local fixture"'), 'the requested page');
      assert.deepEqual((await pages()).map(({ targetId, url }) => [targetId, url]), [[initial.targetId, url.href]]);
      assert.ok(requests.includes(url.pathname + url.search));
      input.end();
    },
  });

  const preview = new PassThrough();
  t.after(() => preview.destroy());
  await runLocalBrowser(preview, { url: url.href, headless: true, afterLaunch: async ({ send }) => {
    const { targetInfos } = await send('Target.getTargets');
    const pages = targetInfos.filter(target => target.type === 'page');
    assert.equal(pages.length, 1);
    const tab = await page(send, pages[0].targetId);
    assert.equal(await tab.evaluate('location.href'), url.href);
    preview.end();
  } });
});
