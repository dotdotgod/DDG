import { pathToFileURL } from 'node:url';
import { createEmbeddedView, MAX_VIEW_CONTROL } from './embedded.mjs';
import { BrowserFailure, browserStage, controlLines, launchChrome } from './runtime.mjs';

function localUrl(raw) {
  const host = typeof raw === 'string' && /^https?:\/\/(localhost|127\.0\.0\.1)(?::[0-9]+)?(?:[/?#]|$)/i.exec(raw)?.[1];
  if (host !== 'localhost' && host !== '127.0.0.1') return;
  const url = !/[\s\u0000-\u001f\u007f\\]/u.test(raw) && URL.parse(raw);
  if (url && url.port !== '0' && url.href.length <= 2048) return url.href;
}

function urlEntry() {
  if (location.href !== 'about:blank') return;
  document.documentElement.lang = 'ko';
  document.documentElement.innerHTML = `<head><meta charset="utf-8">
    <meta http-equiv="Content-Security-Policy" content="default-src 'none'; form-action 'none'; base-uri 'none'">
    <title>DDG Browser</title></head><body><main>
    <h1>로컬 개발 페이지 열기</h1>
    <form><label for="dev-url">개발 서버 주소</label>
    <input id="dev-url" type="text" placeholder="http://localhost:3000/" autocomplete="off" spellcheck="false" size="40">
    <button id="open-dev" type="submit">열기</button></form>
    <p id="entry-status" role="status">localhost 또는 127.0.0.1의 HTTP(S) 주소를 입력하세요.</p></main></body>`;
  const input = document.querySelector('#dev-url');
  const button = document.querySelector('#open-dev');
  const status = document.querySelector('#entry-status');
  let pending = null;
  let departed = false;
  window.addEventListener('pagehide', () => { departed = true; }, { once: true });
  const active = () => !departed && location.href === 'about:blank';
  document.querySelector('form').addEventListener('submit', event => event.preventDefault());
  button.addEventListener('click', event => {
    if (!event.isTrusted || !active()) return;
    pending = input.value;
    button.disabled = true;
    status.textContent = '개발 페이지를 여는 중입니다.';
  });
  return {
    take() {
      if (!active()) return false;
      const url = pending;
      pending = null;
      return url;
    },
    reject(message) {
      button.disabled = false;
      status.textContent = message;
      input.focus();
    },
  };
}

async function openUrlEntry(send, targetId) {
  const { sessionId } = await send('Target.attachToTarget', { targetId, flatten: true });
  const cdp = (method, params) => send(method, params, sessionId);
  const detach = () => send('Target.detachFromTarget', { sessionId }).catch(() => {});
  try {
    const { frameTree: { frame: { id: frameId } } } = await cdp('Page.getFrameTree');
    const { executionContextId: contextId } = await cdp('Page.createIsolatedWorld', { frameId, worldName: 'ddg-local-entry' });
    const { result, exceptionDetails } = await cdp('Runtime.evaluate', { contextId, expression: `(${urlEntry})()` });
    if (exceptionDetails || !result.objectId) throw new Error('Local browser needs its original blank tab');
    // Poll only this fixture's object. Navigation does not install another entry point.
    const objectId = result.objectId;
    const call = async (functionDeclaration, args = []) => {
      const { result, exceptionDetails } = await cdp('Runtime.callFunctionOn', {
        objectId, functionDeclaration, arguments: args.map(value => ({ value })), returnByValue: true,
      });
      if (exceptionDetails) throw new Error('Could not access the local browser entry form');
      return result.value;
    };
    return { call, detach, navigate: url => cdp('Page.navigate', { url }) };
  } catch (error) {
    await detach();
    throw error;
  }
}

async function followEntry(entry, stopped) {
  try {
    while (!stopped()) {
      const rawUrl = await entry.call('function () { return this.take(); }');
      if (rawUrl === false || stopped()) return;
      if (rawUrl !== null) {
        const url = localUrl(rawUrl);
        if (url) {
          const { errorText } = await entry.navigate(url);
          if (!errorText) return;
        }
        await entry.call('function (message) { this.reject(message); }', [
          url ? '개발 페이지를 열지 못했습니다.' : 'localhost 또는 127.0.0.1의 HTTP(S) 주소를 입력하세요.',
        ]);
      }
      await new Promise(resolve => setTimeout(resolve, 150));
    }
  } catch {
    // Leaving or closing the entry must not stop ordinary browsing.
  } finally {
    await entry.detach();
  }
}

export async function runLocalBrowser(input, {
  headless = false, afterLaunch, embedded, pool, onFailure, url,
} = {}) {
  const startUrl = url === undefined ? undefined : localUrl(url);
  if (url !== undefined && !startUrl) throw new Error('Expected a local HTTP(S) URL');
  const { promise: ended, resolve: end } = Promise.withResolvers();
  const invalid = () => {
    if (!pool) return;
    onFailure?.(new BrowserFailure('INVALID_CONTROL'));
    return false;
  };
  const read = embedded && controlLines(() => MAX_VIEW_CONTROL, line => {
    if (!embedded.receive(line)) return invalid();
  }, invalid);
  const events = ['end', 'close', 'error'];
  for (const event of events) input.once(event, end);
  let chrome;
  let stopped = false;
  try {
    if (input.readableEnded || input.destroyed) return;
    if (read) {
      input.setEncoding('utf8');
      input.on('data', read);
    } else input.resume();
    chrome = pool ? await (await pool).open({ onFailure }) :
      await browserStage('CHROME_LAUNCH_FAILED', () => launchChrome({ headless: !!embedded || headless }));
    const done = Promise.race([ended, chrome.disconnected]);
    const { promise: noPages, resolve: lastPageClosed, reject: discoveryFailed } = Promise.withResolvers();
    async function checkPages() {
      const { targetInfos } = await chrome.send('Target.getTargets');
      const pages = targetInfos.filter(target => target.type === 'page');
      if (!pages.length) lastPageClosed();
      return pages;
    }
    chrome.onEvent(method => {
      if (method === 'Target.targetDestroyed') checkPages().catch(discoveryFailed);
    });
    const observe = async () => {
      const pages = await browserStage('CDP_ATTACH_FAILED', async () => {
        await chrome.send('Target.setDiscoverTargets', { discover: true });
        return checkPages();
      });
      const initial = pages.find(target => target.url === 'about:blank');
      if (stopped) return;
      if (!pages.length) return;
      const targetId = (initial ?? pages[0]).targetId;
      let entry;
      if (startUrl) {
        const { sessionId } = await browserStage('CDP_ATTACH_FAILED', () =>
          chrome.send('Target.attachToTarget', { targetId, flatten: true }));
        try {
          await chrome.send('Page.navigate', { url: startUrl }, sessionId);
        } finally {
          await chrome.send('Target.detachFromTarget', { sessionId }).catch(() => {});
        }
      } else if (!embedded && initial) entry = await browserStage('CDP_ATTACH_FAILED', () => openUrlEntry(chrome.send, targetId));
      if (stopped) return;
      embedded?.start(chrome, targetId);
      await Promise.all([entry && followEntry(entry, () => stopped), afterLaunch?.(chrome)]);
      await noPages;
    };
    await Promise.race([done, observe(), noPages]);
  } catch (error) {
    onFailure?.(error);
    throw error;
  } finally {
    stopped = true;
    embedded?.close();
    if (read) input.off('data', read);
    for (const event of events) input.off(event, end);
    input.pause();
    await chrome?.close();
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const embedded = process.env.DDG_BROWSER_EMBEDDED === '1' ? createEmbeddedView(process.stdout, { local: true }) : undefined;
  runLocalBrowser(process.stdin, { embedded }).catch(() => {
    console.error('Local browser startup or shutdown failed');
    process.exitCode = 1;
  });
}
