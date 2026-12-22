import { EventEmitter } from 'node:events';
import { PassThrough } from 'node:stream';
import { pathToFileURL } from 'node:url';
import { createEmbeddedView, MAX_VIEW_CONTROL } from './embedded.mjs';
import { runLocalBrowser } from './local-browser.mjs';
import { bindRoute } from './policy.mjs';
import { BrowserFailure, browserStage, controlLines, launchChrome, launchChromePool } from './runtime.mjs';
import { startServiceProxy } from './proxy.mjs';
import { createServiceBridge } from './service-sdk.mjs';

// Match the launcher's flat descriptor before JSON.parse can discard duplicate keys.
const grantField = String.raw`[ \t\r]*"(?:serviceId|protocol|port)"[ \t\r]*:[ \t\r]*(?:"[a-z0-9_-]+"|0|[1-9][0-9]*)[ \t\r]*`;
const grantFrame = new RegExp(String.raw`^[ \t\r]*\{[ \t\r]*"grant"[ \t\r]*:[ \t\r]*\{(?:${grantField},){2}${grantField}\}[ \t\r]*\}[ \t\r]*$`);

const MAX_CONTROL = 256;
const MAX_BOOTSTRAP = 8 * 1024 * 1024;

export async function runServiceBrowser(input, {
  headless = false, resolve, dial, afterNavigate, embedded, pool, onFailure,
} = {}) {
  // Stdin is the launcher control pipe, never a page-facing interface.
  let bound, startUrl, serviceId;
  const pins = [];
  const routing = { remote: true, connected: true, services: pins };
  const rebind = () => { bound = bindRoute(startUrl, routing, pins.map(pin => pin.serviceId)); };
  const revoked = new Set();
  const config = Promise.withResolvers();
  const expired = Promise.withResolvers();
  let received = false;
  let lost = false;
  let bridge, proxy, chrome;
  function lose() {
    lost = true;
    bridge?.close();
    proxy?.close();
    expired.resolve();
    config.reject(new Error('Service browser bootstrap closed'));
    return false;
  }
  const fail = error => { onFailure?.(error); return lose(); };
  const invalid = () => fail(new BrowserFailure(received ? 'INVALID_CONTROL' : 'INVALID_BOOTSTRAP'));
  const parse = controlLines(() => received ? (embedded ? MAX_VIEW_CONTROL : MAX_CONTROL) : MAX_BOOTSTRAP, line => {
    if (!received) {
      try {
        const boot = JSON.parse(line);
        if (typeof boot.url !== 'string' || !['http:', 'https:'].includes(new URL(boot.url).protocol)) {
          throw new Error('Invalid start URL');
        }
        bridge = createServiceBridge(boot);
        startUrl = boot.url;
        pins.push(...bridge.sdk.list());
        rebind();
        ({ serviceId } = bound(startUrl, routing));
        received = true;
        config.resolve(boot);
      } catch (error) {
        config.reject(error);
        return invalid();
      }
    } else if (embedded?.receive(line)) {
      return;
    } else if (line.length > MAX_CONTROL) {
      return invalid();
    } else if (grantFrame.test(line)) {
      try {
        const { grant } = JSON.parse(line);
        if (Object.keys(grant).length !== 3) return invalid();
        bridge.grant(grant);
        pins.push(grant);
        rebind();
      } catch {
        return invalid();
      }
    } else {
      // Match the complete one-key frame, including rejecting duplicate JSON keys.
      const serviceId = /^[ \t\r]*\{[ \t\r]*"revoke"[ \t\r]*:[ \t\r]*"(svc_[0-9a-f-]+)"[ \t\r]*\}[ \t\r]*$/.exec(line)?.[1];
      if (!serviceId || !pins.some(pin => pin.serviceId === serviceId)) return invalid();
      if (revoked.has(serviceId)) return;
      revoked.add(serviceId);
      bridge.revoke(serviceId);
      proxy?.revoke(serviceId);
    }
  }, invalid);
  const read = chunk => { if (!lost) parse(chunk); };
  input.setEncoding('utf8');
  for (const event of ['end', 'close', 'error']) input.once(event, lose);
  input.on('data', read);
  try {
    const boot = await config.promise;
    if (lost) return;
    if (serviceId && new URL(boot.url).protocol === 'https:') {
      const error = new Error('Mesh TLS start URL is unsupported');
      onFailure?.(new BrowserFailure('INVALID_BOOTSTRAP', error));
      throw error;
    }
    // Proxy and CDP share the binding; an entire control record is applied in one turn.
    proxy = await startServiceProxy({ sdk: bridge.sdk, resolve, dial, pins, bound: (url, options) => bound(url, options) });
    if (lost) return;
    const meshId = url => bound(url, routing).serviceId;
    const meshRedirects = new Map();
    // Eviction fails closed; keep only single-use evidence from pinned redirect responses.
    const maxPendingRedirects = 256;
    function onFetch(method, params, session, send) {
      if (lost || !method.startsWith('Fetch.')) return;
      const { requestId, authChallenge } = params;
      if (method === 'Fetch.requestPaused') {
        const { request, responseStatusCode, responseErrorReason, responseHeaders } = params;
        const mesh = meshId(request.url);
        const fail = () => send('Fetch.failRequest', { requestId, errorReason: 'BlockedByClient' }, session).catch(fetchFailed);
        if (mesh && (revoked.has(mesh) || request.url.startsWith('https:'))) return fail();
        const key = id => JSON.stringify([session, id]);
        if (responseStatusCode === undefined && responseErrorReason === undefined) {
          const { redirectedRequestId } = params;
          if (redirectedRequestId !== undefined) {
            const previous = key(redirectedRequestId);
            const verifiedTarget = meshRedirects.get(previous);
            meshRedirects.delete(previous);
            if (mesh && verifiedTarget !== request.url) return fail();
          }
          send('Fetch.continueRequest', { requestId, interceptResponse: true }, session).catch(fetchFailed);
        } else {
          if ([301, 302, 303, 307, 308].includes(responseStatusCode)) {
            const locations = responseHeaders?.filter(({ name }) => name.toLowerCase() === 'location') ?? [];
            for (const { value } of locations) {
              let target;
              try {
                target = new URL(value, request.url);
                target.hash = '';
              } catch { continue; }
              if (!meshId(target.href)) continue;
              // An address-bar redirect can keep site=none and omit Referer.
              if (!mesh || locations.length !== 1) return fail();
              if (meshRedirects.size >= maxPendingRedirects) meshRedirects.delete(meshRedirects.keys().next().value);
              meshRedirects.set(key(requestId), target.href);
            }
          }
          send('Fetch.continueResponse', { requestId }, session).catch(fetchFailed);
        }
      } else if (method === 'Fetch.authRequired') {
        const ours = authChallenge.source === 'Proxy' && authChallenge.origin === proxy.origin &&
          authChallenge.scheme === 'basic' && authChallenge.realm === proxy.realm;
        const authChallengeResponse = ours ? { response: 'ProvideCredentials', username: proxy.username,
          password: proxy.password } : { response: 'CancelAuth' };
        send('Fetch.continueWithAuth', { requestId, authChallengeResponse }, session).catch(fetchFailed);
      }
    }
    function fetchFailed(error) {
      if (pool && error.code === -32602) return; // Navigation can cancel a paused request.
      return fail(error instanceof BrowserFailure ? error : new BrowserFailure('FETCH_FAILED', error));
    }
    if (pool) {
      chrome = await (await pool).open({ proxyUrl: proxy.origin, onFetch, onFailure: fail });
    } else {
      chrome = await browserStage('CHROME_LAUNCH_FAILED', () => launchChrome({ headless: !!embedded || headless, proxyUrl: proxy.origin }));
      chrome.onEvent((method, params, session) => onFetch(method, params, session, chrome.send));
      await browserStage('FETCH_FAILED', () => chrome.send('Fetch.enable', { handleAuthRequests: true }));
    }
    if (lost) return;
    const { send } = chrome;
    const disconnected = Promise.race([expired.promise, chrome.disconnected]);
    const { targetId, sessionId } = await browserStage('CDP_ATTACH_FAILED', async () => {
      const { targetInfos } = await send('Target.getTargets');
      const { targetId } = targetInfos.find(target => target.type === 'page');
      return { targetId, ...await send('Target.attachToTarget', { targetId, flatten: true }) };
    });

    const navigated = await Promise.race([
      disconnected.then(() => false),
      send('Page.navigate', { url: boot.url }, sessionId).then(() => true),
    ]);
    if (!navigated || lost || chrome.connected === false) return;
    embedded?.start(chrome, targetId);
    if (afterNavigate) await Promise.race([disconnected, afterNavigate(chrome, sessionId)]);
    await disconnected;
  } catch (error) {
    // Publish the source before cleanup can disconnect the shared engine.
    if (!lost) onFailure?.(error);
    throw error;
  } finally {
    embedded?.close();
    bridge?.close();
    proxy?.close();
    await chrome?.close();
    input.off('data', read);
    for (const event of ['end', 'close', 'error']) input.off(event, lose);
    input.pause();
  }
}

const MAX_EVENT = 12 * 1024 * 1024;
const MAX_OPEN = 128;
const MAX_IDS = 65_536;
const failureCodes = new Set([
  'CHROME_LAUNCH_FAILED', 'CONTEXT_CREATE_FAILED', 'CDP_ATTACH_FAILED', 'POOL_LIMIT_EXCEEDED',
  'CONTROL_QUEUE_OVERFLOW', 'INVALID_BOOTSTRAP', 'INVALID_CONTROL', 'FETCH_FAILED',
  'CHROME_DISCONNECTED', 'CONTEXT_FAILED',
]);
const failureCode = error => error instanceof BrowserFailure && failureCodes.has(error.diagnostic)
  ? error.diagnostic : 'CONTEXT_FAILED';

export async function runBrowserPool(input, output, launch = launchChromePool) {
  const channels = new Map();
  const seen = new Set();
  const lifetime = new AbortController();
  const { promise: ended, resolve: end } = Promise.withResolvers();
  let engine, shutdown, fatal, stopping, outputBroken;
  function stop(error) {
    if (stopping) return false;
    fatal = error;
    stopping = true;
    for (const channel of channels.values()) channel.stop(error);
    shutdown = engine?.then(pool => pool.close(), () => {});
    lifetime.abort();
    if (error) input.pause();
    end();
    return false;
  }
  function write(id, op, payload = '', callback = () => {}) {
    const prefix = `${id}\t${op}\t`;
    const size = Buffer.byteLength(payload) + 1;
    if (outputBroken || output.destroyed || size > MAX_EVENT || output.writableLength + prefix.length + size > 4 * MAX_EVENT) {
      const error = new BrowserFailure(output.destroyed ? 'CONTEXT_FAILED' : 'CONTROL_QUEUE_OVERFLOW');
      outputBroken = true;
      stop(error);
      callback(error);
    } else output.write(prefix + payload + '\n', callback);
  }
  function open(id, remote) {
    if (!engine) {
      engine = launch(lifetime.signal);
      engine.then(pool => {
        pool.disconnected.then(() => stop(new BrowserFailure('CHROME_DISCONNECTED')));
      }, stop);
    }
    const pipe = new PassThrough({ highWaterMark: MAX_VIEW_CONTROL });
    const events = new EventEmitter();
    const channel = {
      pipe,
      bootstrap: remote,
      stop(error) {
        if (channel.closed) return;
        if (error) failed = failureCode(error);
        channel.closed = true;
        events.destroyed = true;
        events.emit('close');
        pipe.destroy();
      },
    };
    let failed;
    events.write = (line, callback) => {
      if (channel.closed) callback(new Error('Browser channel closed'));
      else write(id, 'D', line.slice(0, -1), callback);
    };
    channels.set(id, channel);
    const onFailure = error => channel.stop(error);
    const options = { embedded: createEmbeddedView(events, { pooled: true, local: !remote,
      onOverflow: () => onFailure(new BrowserFailure('CONTROL_QUEUE_OVERFLOW')) }), pool: engine, onFailure };
    const run = remote ? runServiceBrowser : runLocalBrowser;
    channel.done = run(pipe, options).catch(onFailure).finally(() => {
      channel.stop();
      channels.delete(id);
      if (!outputBroken) return new Promise(resolve => write(id, failed ? 'E' : 'C', failed, () => resolve()));
    });
  }
  const malformed = () => stop(new BrowserFailure('INVALID_CONTROL'));
  const parse = controlLines(() => MAX_BOOTSTRAP + 23, line => {
    if (stopping) return false;
    const header = /^([1-9][0-9]{0,19})\t([ODC])\t/.exec(line);
    if (!header) return malformed();
    const [prefix, id, op] = header;
    const payload = line.slice(prefix.length);
    const channel = channels.get(id);
    if (op === 'O') {
      if (seen.has(id)) return malformed();
      if (seen.size >= MAX_IDS) return write(id, 'E', 'POOL_LIMIT_EXCEEDED');
      seen.add(id);
      if (channels.size >= MAX_OPEN) return write(id, 'E', 'POOL_LIMIT_EXCEEDED');
      if (Buffer.byteLength(payload) > MAX_CONTROL) return write(id, 'E', 'INVALID_BOOTSTRAP');
      const match = /^[ \t\r]*\{[ \t\r]*"remote"[ \t\r]*:[ \t\r]*(true|false)[ \t\r]*\}[ \t\r]*$/.exec(payload);
      if (!match) return write(id, 'E', 'INVALID_BOOTSTRAP');
      open(id, match[1] === 'true');
    } else if (!seen.has(id) && seen.size < MAX_IDS) {
      return malformed();
    } else if (channel && !channel.closed) {
      if (op === 'C') channel.stop(payload ? new BrowserFailure('INVALID_CONTROL') : undefined);
      else if (Buffer.byteLength(payload) > (channel.bootstrap ? MAX_BOOTSTRAP : MAX_VIEW_CONTROL)) {
        channel.stop(new BrowserFailure(channel.bootstrap ? 'INVALID_BOOTSTRAP' : 'INVALID_CONTROL'));
      }
      else {
        channel.bootstrap = false;
        channel.pipe.write(payload + '\n');
        if (channel.pipe.readableLength + channel.pipe.writableLength > MAX_VIEW_CONTROL) {
          channel.stop(new BrowserFailure('CONTROL_QUEUE_OVERFLOW'));
        }
      }
    }
  }, malformed);
  input.setEncoding('utf8');
  const eof = () => stop();
  input.once('end', eof);
  input.once('close', eof);
  input.on('error', stop);
  const outputFailed = error => { outputBroken = true; stop(error); };
  output.on('error', outputFailed);
  input.on('data', parse);
  try {
    await ended;
    const settled = await Promise.allSettled([shutdown, ...[...channels.values()].map(channel => channel.done)]);
    if (fatal) throw fatal;
    const rejected = settled.find(result => result.status === 'rejected');
    if (rejected) throw rejected.reason;
  } finally {
    input.off('data', parse);
    input.off('error', stop);
    input.off('end', eof);
    input.off('close', eof);
    if (fatal) input.destroy();
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const isEmbedded = process.env.DDG_BROWSER_EMBEDDED === '1';
  const run = isEmbedded && process.env.DDG_BROWSER_POOL === '1'
    ? runBrowserPool(process.stdin, process.stdout)
    : runServiceBrowser(process.stdin, {
        embedded: isEmbedded ? createEmbeddedView(process.stdout) : undefined,
      });
  run.catch(() => {
    // Bootstrap may contain secrets; do not print malformed input or CDP payloads.
    console.error('Service browser startup or shutdown failed');
    process.exitCode = 1;
  });
}
