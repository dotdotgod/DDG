import { spawn } from 'node:child_process';
import { constants } from 'node:fs';
import { access, lstat, mkdir, mkdtemp, readFile, realpath, rename, rm, stat, writeFile } from 'node:fs/promises';
import { tmpdir, userInfo } from 'node:os';
import { basename, dirname, isAbsolute, join, normalize } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';

const COMMAND_TIMEOUT_MS = 10_000;

export class BrowserFailure extends Error {
  constructor(diagnostic, cause) {
    super(diagnostic, { cause });
    this.diagnostic = diagnostic;
  }
}

export async function browserStage(diagnostic, work) {
  try { return await work(); }
  catch (cause) {
    throw cause instanceof BrowserFailure ? cause : new BrowserFailure(diagnostic, cause);
  }
}

// Both entry points receive UTF-8 chunks; bootstrap changes the service limit in place.
export function controlLines(limit, onLine, onOverflow) {
  let partial = '';
  let discarding = false;
  return chunk => {
    for (let start = 0; start < chunk.length;) {
      const newline = chunk.indexOf('\n', start);
      const end = newline < 0 ? chunk.length : newline;
      if (!discarding && partial.length + end - start > limit()) {
        partial = '';
        discarding = true;
        if (onOverflow?.() === false) return;
      }
      if (!discarding) partial += chunk.slice(start, end);
      if (newline < 0) return;
      const keepReading = discarding || onLine(partial) !== false;
      partial = '';
      discarding = false;
      if (!keepReading) return;
      start = newline + 1;
    }
  };
}

async function chromeExecutable() {
  if (process.platform === 'linux' && process.env.DDG_HOST_BROWSER_EMBEDDED === '1') {
    const directory = join(dirname(fileURLToPath(import.meta.url)), 'chromium');
    const executable = join(directory, 'chromium');
    const isType = async (path, predicate) => {
      try {
        return predicate(await lstat(path));
      } catch (error) {
        if (error.code !== 'ENOENT') throw error;
        return false;
      }
    };
    if (!await isType(directory, info => info.isDirectory()) ||
        !await isType(executable, info => info.isFile())) {
      throw new Error('Invalid bundled Chromium path');
    }
    await access(executable, constants.X_OK);
    return executable;
  }
  const candidates = {
    darwin: [
      '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome',
      '/Applications/Chromium.app/Contents/MacOS/Chromium',
    ],
    linux: ['/usr/bin/google-chrome', '/usr/bin/google-chrome-stable', '/usr/bin/chromium', '/usr/bin/chromium-browser'],
  }[process.platform] ?? [];
  for (const path of candidates) {
    try {
      await access(path, constants.X_OK);
      return path;
    } catch (error) {
      if (error.code !== 'ENOENT' && error.code !== 'EACCES') throw error;
    }
  }
  throw new Error(
    candidates.length ? `Chrome or Chromium not found at: ${candidates.join(', ')}` : `Chrome launch is not supported on ${process.platform}`,
  );
}

async function configureHostProfile(profile) {
  const dir = join(profile, 'Default');
  await mkdir(dir, { mode: 0o700 }).catch(error => { if (error.code !== 'EEXIST') throw error; });
  if (await realpath(dir) !== dir) throw new Error('Invalid Chrome preferences directory');
  const path = join(dir, 'Preferences');
  const prefs = await realpath(path).then(async resolved => {
    if (resolved !== path) throw new Error('Invalid Chrome preferences path');
    return JSON.parse(await readFile(path, 'utf8'));
  }, error => {
    if (error.code !== 'ENOENT') throw error;
    return {};
  });
  if (prefs.credentials_enable_service === false && prefs.profile?.password_manager_enabled === false &&
      prefs.history?.saving_disabled === true) return;
  prefs.credentials_enable_service = false;
  (prefs.profile ??= {}).password_manager_enabled = false;
  (prefs.history ??= {}).saving_disabled = true;
  const temp = await mkdtemp(join(dir, '.ddg-prefs-'));
  try {
    const staged = join(temp, 'Preferences');
    await writeFile(staged, JSON.stringify(prefs), { flag: 'wx', mode: 0o600 });
    await rename(staged, path);
  } finally { await rm(temp, { force: true, recursive: true }); }
}

export async function launchChrome({ headless = true, proxyUrl, pooled = false, signal, profileDir } = {}) {
  const executable = await chromeExecutable();
  let profile;
  if (profileDir === undefined) {
    profile = await mkdtemp(join(tmpdir(), 'ddg-chrome-'));
  } else {
    if (!isAbsolute(profileDir) || normalize(profileDir) !== profileDir || profileDir.endsWith('/')) {
      throw new Error('Expected a dedicated browser profile directory');
    }
    profile = join(await realpath(dirname(profileDir)), basename(profileDir));
    await mkdir(profile, { mode: 0o700 }).catch(error => { if (error.code !== 'EEXIST') throw error; });
    const info = await stat(profile);
    if (await realpath(profile) !== profile || !info.isDirectory() || info.uid !== process.getuid() || (info.mode & 0o077)) {
      throw new Error('Expected a private browser profile directory');
    }
    await configureHostProfile(profile);
  }
  const removeProfile = () => profileDir === undefined
    ? rm(profile, { recursive: true, force: true, maxRetries: 3 }) : undefined;
  let chrome;
  try {
    signal?.throwIfAborted();
    chrome = spawn(executable, [
      ...(headless === false ? [] : ['--headless']),
      ...(proxyUrl ? [`--proxy-server=${proxyUrl}`, '--proxy-bypass-list=<-loopback>'] : []),
      ...(proxyUrl || pooled ? ['--disable-quic', '--dns-prefetch-disable',
        '--force-webrtc-ip-handling-policy=disable_non_proxied_udp'] : []),
      ...(pooled || profileDir !== undefined ? ['--disable-extensions'] : []),
      ...(pooled ? ['--no-startup-window'] : []),
      '--remote-debugging-pipe', `--user-data-dir=${profile}`,
      '--no-first-run', '--no-default-browser-check', '--disable-background-networking',
      '--disable-crashpad-for-testing',
      ...(profileDir === undefined ? ['--use-mock-keychain', '--password-store=basic'] : ['--profile-directory=Default']),
      'about:blank',
    ], {
      cwd: profile,
      // Do not inherit session/API tokens, proxy credentials, or the user's browser paths.
      env: {
        PATH: '/usr/bin:/bin',
        // macOS Chrome needs the OS account home to find its default Keychain.
        HOME: process.platform === 'darwin' && profileDir !== undefined ? userInfo().homedir : profile,
        TMPDIR: profile, XDG_CONFIG_HOME: profile, XDG_CACHE_HOME: profile,
        ...(headless === false && process.platform === 'linux' ? {
          DISPLAY: process.env.DISPLAY, XAUTHORITY: process.env.XAUTHORITY,
          WAYLAND_DISPLAY: process.env.WAYLAND_DISPLAY, XDG_RUNTIME_DIR: process.env.XDG_RUNTIME_DIR,
        } : {}),
      },
      stdio: ['ignore', 'ignore', 'ignore', 'pipe', 'pipe'],
    });
  } catch (error) {
    await removeProfile();
    throw error;
  }

  const [, , , writer, reader] = chrome.stdio;
  const pending = new Map();
  const events = new Set();
  let nextId = 0;
  let transportError;
  let closing;
  const { promise: disconnected, resolve: notifyDisconnect } = Promise.withResolvers();
  const exited = new Promise(resolve => {
    chrome.once('exit', () => resolve(true));
    chrome.on('error', error => {
      if (!chrome.pid) resolve(true);
      disconnect(error);
    });
  });

  function rejectPending(error) {
    for (const { reject, timer } of pending.values()) {
      clearTimeout(timer);
      reject(error);
    }
    pending.clear();
  }

  function disconnect(error) {
    transportError ??= pooled ? new BrowserFailure('CHROME_DISCONNECTED', error) : error;
    notifyDisconnect();
    rejectPending(transportError);
    // Keep cleanup available to close() even if Chrome exits first.
    close().catch(() => {});
  }

  function close() {
    return closing ??= (async () => {
      rejectPending(new Error('Chrome is closing'));
      if (!transportError) {
        writer.end(JSON.stringify({ id: ++nextId, method: 'Browser.close' }) + '\0');
      } else {
        writer.destroy();
      }
      try {
        if (!await Promise.race([exited, delay(2_000, false, { ref: false })])) {
          chrome.kill('SIGKILL');
          if (!await Promise.race([exited, delay(pooled ? 2_000 : 5_000, false, { ref: false })])) {
            throw new Error('Chrome did not exit after SIGKILL');
          }
        }
        await removeProfile();
      } finally {
        signal?.removeEventListener('abort', abort);
        writer.destroy();
        reader.destroy();
      }
    })();
  }

  async function send(method, params = {}, sessionId) {
    if (transportError) throw transportError;
    if (closing) throw new Error('Chrome is closing');
    const id = ++nextId;
    const frame = JSON.stringify({ id, method, params, sessionId }) + '\0';
    if (pooled && (pending.size >= 1024 || writer.writableLength + Buffer.byteLength(frame) > 32 * 1024 * 1024)) {
      throw new BrowserFailure('CONTROL_QUEUE_OVERFLOW');
    }
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        pending.delete(id);
        reject(new Error(`CDP ${method} timed out after ${COMMAND_TIMEOUT_MS} ms`));
      }, COMMAND_TIMEOUT_MS);
      pending.set(id, { resolve, reject, timer });
      writer.write(frame, error => {
        if (error) disconnect(error);
      });
    });
  }

  const abort = () => { close().catch(() => {}); };
  signal?.addEventListener('abort', abort, { once: true });
  if (signal?.aborted) abort();
  writer.on('error', disconnect);
  reader.on('error', disconnect);
  reader.once('end', () => disconnect(new Error('Chrome closed the CDP pipe')));
  chrome.once('exit', (code, signal) => disconnect(new Error(`Chrome exited (${signal ?? code})`)));

  // CDP pipe frames are NUL-delimited, not aligned to stream chunks.
  let partial = '';
  reader.setEncoding('utf8');
  reader.on('data', chunk => {
    const frames = (partial + chunk).split('\0');
    partial = frames.pop();
    if (pooled && (partial.length > 32 * 1024 * 1024 || frames.some(frame => frame.length > 32 * 1024 * 1024))) {
      disconnect(new Error('Chrome pool CDP frame too large'));
      return;
    }
    for (const frame of frames) {
      let response;
      try {
        response = JSON.parse(frame);
      } catch (cause) {
        disconnect(new Error('Invalid JSON from Chrome CDP pipe', { cause }));
        return;
      }
      if (response.method) {
        for (const listener of events) listener(response.method, response.params, response.sessionId);
        continue;
      }
      const request = pending.get(response.id);
      if (!request) continue;
      pending.delete(response.id);
      clearTimeout(request.timer);
      if (response.error) {
        const { code, message, data } = response.error;
        request.reject(Object.assign(new Error(message), { code, data }));
      } else {
        request.resolve(response.result);
      }
    }
  });

  try {
    await send('Browser.getVersion');
    return { send, close, disconnected, get connected() { return !transportError && !closing; },
      onEvent(listener) {
        events.add(listener);
        return () => events.delete(listener);
      } };
  } catch (error) {
    try {
      await close();
    } catch (cleanupError) {
      throw new AggregateError([error, cleanupError], 'Chrome startup and cleanup failed');
    }
    throw error;
  }
}

// One browser connection owns discovery and the Cloud interception sessions. Callers never
// get the root connection, and a private screenshot context belongs to its creating child.
export async function launchChromePool(signal) {
  const chrome = await launchChrome({ pooled: true, signal })
    .catch(cause => { throw new BrowserFailure('CHROME_LAUNCH_FAILED', cause); });
  const root = chrome.send;
  const contexts = new Map();
  const targets = new Map();
  const sessions = new Map();
  const guards = new Map();
  const autoAttach = filter => ({ autoAttach: true, waitForDebuggerOnStart: true, flatten: true, filter });
  const pages = [{ type: 'page' }, { type: 'shared_worker' }, { type: 'service_worker' }, { exclude: true }];
  const related = [{ type: 'iframe' }, { type: 'worker' }, { exclude: true }];
  const deliver = (owner, ...event) => {
    for (const listener of owner.listeners) listener(...event);
  };
  function confirmGuard(owner, targetId) {
    root('Target.getTargetInfo', { targetId }).then(() => {
      if (!owner.closed && !guards.has(targetId)) owner.fail('FETCH_FAILED');
    }, error => {
      if (!owner.closed && !(error.code === -32602 && error.message === 'No target with given id found')) owner.fail('FETCH_FAILED', error);
    });
  }
  const unsubscribe = chrome.onEvent((method, params, parent) => {
    const info = params.targetInfo;
    if (method === 'Target.targetCreated' || method === 'Target.targetInfoChanged') {
      const owner = contexts.get(info.browserContextId);
      if (!owner || owner.closed) return;
      if (targets.size >= 4096 && !targets.has(info.targetId)) return owner.fail('POOL_LIMIT_EXCEEDED');
      targets.set(info.targetId, info);
      if (method === 'Target.targetCreated' && owner.cloud && owner.primary === info.browserContextId && info.type === 'page') {
        confirmGuard(owner, info.targetId);
      }
      deliver(owner, method, params);
    } else if (method === 'Target.targetDestroyed') {
      const owner = contexts.get(targets.get(params.targetId)?.browserContextId);
      targets.delete(params.targetId);
      guards.delete(params.targetId);
      if (owner) deliver(owner, method, params);
    } else if (method === 'Target.attachedToTarget') {
      const { sessionId, waitingForDebugger } = params;
      const owner = contexts.get(info.browserContextId);
      const cloud = waitingForDebugger && owner?.cloud && owner.primary === info.browserContextId;
      const guard = cloud && (info.type === 'page' || info.type === 'iframe');
      if (owner && !owner.closed) {
        if (sessions.size >= 4096) return owner.fail('POOL_LIMIT_EXCEEDED');
        sessions.set(sessionId, { owner, contextId: info.browserContextId, targetId: info.targetId, guard });
        deliver(owner, method, params, parent);
      }
      if (waitingForDebugger) {
        const setup = (async () => {
          if (guard) {
            await browserStage('FETCH_FAILED', () => root('Fetch.enable', { handleAuthRequests: true }, sessionId));
          }
          await browserStage('CDP_ATTACH_FAILED', async () => {
            if (cloud) await root('Target.setAutoAttach', autoAttach(related), sessionId);
            await root('Runtime.runIfWaitingForDebugger', {}, sessionId);
          });
        })();
        if (guard) guards.set(info.targetId, { contextId: info.browserContextId, sessionId, setup });
        setup.catch(error => { if (sessions.has(sessionId) && !owner?.closed) owner?.fail('CDP_ATTACH_FAILED', error); });
      }
    } else if (method === 'Target.detachedFromTarget') {
      const session = sessions.get(params.sessionId);
      sessions.delete(params.sessionId);
      if (session) {
        const { owner, targetId, guard } = session;
        deliver(owner, method, params, parent);
        if (guard) {
          if (guards.get(targetId)?.sessionId === params.sessionId) guards.delete(targetId);
          if (!owner.closed && contexts.has(session.contextId)) confirmGuard(owner, targetId);
        }
      }
    } else {
      const session = sessions.get(parent);
      if (session && (!method.startsWith('Fetch.') || session.guard)) deliver(session.owner, method, params, parent);
    }
  });
  let shuttingDown = false;
  const close = () => {
    shuttingDown = true;
    unsubscribe();
    return chrome.close();
  };
  try {
    await root('Target.setDiscoverTargets', { discover: true });
    await root('Target.setAutoAttach', autoAttach(pages));
  } catch (error) {
    await close().catch(() => {});
    throw new BrowserFailure('CDP_ATTACH_FAILED', error);
  }

  return { close, disconnected: chrome.disconnected, async open({ proxyUrl, onFetch, onFailure } = {}) {
    const { promise: disconnected, resolve: disconnect } = Promise.withResolvers();
    const owned = new Set();
    const listeners = new Set(onFetch ? [(...args) => onFetch(...args, send)] : []);
    const disposing = new Map();
    const owner = { listeners, cloud: Boolean(proxyUrl), fail(diagnostic, cause) {
      onFailure?.(cause instanceof BrowserFailure ? cause : new BrowserFailure(diagnostic, cause));
      disconnect();
    } };
    const configure = proxyUrl ? { proxyServer: proxyUrl, proxyBypassList: '<-loopback>' } : { proxyServer: 'direct://' };
    async function createContext(options) {
      let result;
      try {
        result = await root('Target.createBrowserContext', options);
      } catch (error) {
        // A missing response may have left a live but unidentified context behind.
        if (error.code === undefined) {
          owner.fail('CONTEXT_CREATE_FAILED', error);
          await close().catch(() => {});
        }
        throw error;
      }
      const { browserContextId } = result;
      owned.add(browserContextId);
      if (owner.closed) {
        await dispose(browserContextId);
        throw new Error('Browser context closed');
      }
      contexts.set(browserContextId, owner);
      return browserContextId;
    }
    function dispose(browserContextId) {
      if (!disposing.has(browserContextId)) {
        contexts.delete(browserContextId);
        const pending = (shuttingDown ? Promise.resolve() : root('Target.disposeBrowserContext', { browserContextId })).catch(async error => {
          if (shuttingDown) return;
          // Uncertain disposal is fatal even if a caller swallows its screenshot error.
          owner.fail('CONTEXT_FAILED', error);
          await close().catch(() => {});
          throw error;
        }).finally(() => {
          for (const [id, info] of targets) if (info.browserContextId === browserContextId) targets.delete(id);
          for (const [id, info] of sessions) if (info.contextId === browserContextId) sessions.delete(id);
          for (const [id, info] of guards) if (info.contextId === browserContextId) guards.delete(id);
          disposing.delete(browserContextId);
          owned.delete(browserContextId);
        });
        disposing.set(browserContextId, pending);
      }
      return disposing.get(browserContextId);
    }
    let closing;
    function closeContext() {
      owner.closed = true;
      disconnect();
      listeners.clear();
      return closing ??= Promise.all([...owned].map(dispose));
    }
    const check = allowed => { if (!allowed) throw new Error('CDP command outside browser context'); };
    async function send(method, params = {}, sessionId) {
      check(!owner.closed);
      if (sessionId !== undefined) {
        const session = sessions.get(sessionId);
        if (method.startsWith('Fetch.') && session === undefined) return;
        check(session?.owner === owner && contexts.has(session.contextId) &&
          /^(?:Page|Runtime|Input|Emulation|DOM|Network|Fetch)\./.test(method));
        try {
          return await root(method, params, sessionId);
        } catch (error) {
          if (!method.startsWith('Fetch.') || sessions.has(sessionId)) throw error;
        }
      }
      const { targetId, browserContextId = owner.primary } = params;
      switch (method) {
        case 'Target.setDiscoverTargets': return {};
        case 'Target.getTargets': {
          const { targetInfos } = await root(method);
          return { targetInfos: targetInfos.filter(info => owned.has(info.browserContextId)) };
        }
        case 'Target.createBrowserContext':
          check(owned.size === 1 && contexts.has(owner.primary));
          return { browserContextId: await createContext(configure) };
        case 'Target.disposeBrowserContext':
          check(browserContextId !== owner.primary && owned.has(browserContextId));
          return dispose(browserContextId);
        case 'Target.createTarget': {
          check(owned.has(browserContextId) && contexts.has(browserContextId) && params.url === 'about:blank');
          const result = await root(method, { url: params.url, browserContextId, background: true });
          if (owner.cloud && browserContextId === owner.primary) {
            const setup = guards.get(result.targetId)?.setup;
            check(setup);
            await setup;
          }
          return result;
        }
        case 'Target.activateTarget':
        case 'Target.attachToTarget':
        case 'Target.closeTarget':
        case 'Target.getTargetInfo':
          check(owned.has(targets.get(targetId)?.browserContextId));
          // Native selects virtual tabs. Activating a Chromium window would steal another child's focus.
          if (method === 'Target.activateTarget') return {};
          return root(method, method === 'Target.attachToTarget' ? { targetId, flatten: true } : { targetId });
        case 'Target.detachFromTarget':
          check(sessions.get(params.sessionId)?.owner === owner && !sessions.get(params.sessionId).guard);
          return root(method, { sessionId: params.sessionId });
        default: throw new Error('CDP command outside browser context');
      }
    }
    try {
      owner.primary = await browserStage('CONTEXT_CREATE_FAILED', () => createContext(configure));
      await browserStage('CONTEXT_CREATE_FAILED', () => send('Target.createTarget', { url: 'about:blank' }));
      return { send, close: closeContext, disconnected, get connected() { return !owner.closed && chrome.connected; },
        onEvent(listener) { listeners.add(listener); return () => listeners.delete(listener); } };
    } catch (error) {
      await closeContext().catch(() => {});
      throw error;
    }
  } };
}
