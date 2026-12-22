import { setTimeout as delay } from 'node:timers/promises';
import { controlLines, launchChrome } from './runtime.mjs';
import { createEmbeddedView, MAX_VIEW_CONTROL } from './embedded.mjs';

const MAX_SDP = 32 * 1024;
const MAX_JPEG = 4 * 1024 * 1024;
const failure = { error: 'unavailable' };
const exact = (value, ...keys) => value && typeof value === 'object' && !Array.isArray(value) &&
  Object.keys(value).length === keys.length && keys.every(key => Object.hasOwn(value, key));
const captureId = id => Number.isSafeInteger(id) && id > 0;
const validSdp = sdp => typeof sdp === 'string' && Buffer.byteLength(sdp) <= MAX_SDP &&
  sdp.startsWith('v=0\r\n') && !sdp.includes('\0');

// Runs only in the isolated world of a dedicated blank target, never in the viewed page.
function installRtc(MAX_JPEG) {
  const peer = new RTCPeerConnection({ iceServers: [] });
  const chunkSize = 16 * 1024;
  let channel, incoming, complete, waiter;
  function attach(candidate) {
    if (channel || candidate.label !== 'ddg-browser' || !candidate.ordered ||
        candidate.maxRetransmits !== null || candidate.maxPacketLifeTime !== null) return candidate.close();
    channel = candidate;
    channel.onmessage = ({ data }) => {
      if (typeof data !== 'string' || data.length > chunkSize || !data.length) return channel.close();
      if (!incoming) {
        let id, length;
        try { [id, length] = JSON.parse(data); } catch { return channel.close(); }
        if (!Number.isSafeInteger(id) || id <= 0 || !Number.isInteger(length) || length <= 0 || length > MAX_JPEG) {
          return channel.close();
        }
        complete = undefined;
        incoming = { id, length, size: 0, chunks: [] };
      } else {
        if (data.length !== Math.min(chunkSize, incoming.length - incoming.size)) return channel.close();
        incoming.chunks.push(data);
        incoming.size += data.length;
        if (incoming.size === incoming.length) {
          complete = { id: incoming.id, jpeg: incoming.chunks.join('') };
          incoming = undefined;
          if (waiter?.id === complete.id) waiter.finish();
        }
      }
    };
    channel.onclose = () => { complete = incoming = undefined; waiter?.finish(); };
  }
  peer.ondatachannel = ({ channel }) => attach(channel);
  async function gather() {
    if (peer.iceGatheringState !== 'complete') await new Promise((resolve, reject) => {
      const timer = setTimeout(() => { peer.removeEventListener('icegatheringstatechange', change); reject(); }, 3000);
      function change() {
        if (peer.iceGatheringState !== 'complete') return;
        peer.removeEventListener('icegatheringstatechange', change);
        clearTimeout(timer);
        resolve();
      }
      peer.addEventListener('icegatheringstatechange', change);
    });
    return peer.localDescription.sdp;
  }
  globalThis.ddgRtc = {
    async offer() {
      attach(peer.createDataChannel('ddg-browser'));
      await peer.setLocalDescription(await peer.createOffer());
      return gather();
    },
    async accept(sdp) {
      await peer.setRemoteDescription({ type: 'offer', sdp });
      await peer.setLocalDescription(await peer.createAnswer());
      return gather();
    },
    async answer(sdp) {
      await peer.setRemoteDescription({ type: 'answer', sdp });
    },
    send(id, jpeg) {
      if (!channel || ['failed', 'disconnected', 'closed'].includes(peer.connectionState) ||
          ['closing', 'closed'].includes(channel.readyState)) return 'failed';
      if (channel.readyState !== 'open') return 'connecting';
      if (channel.bufferedAmount || jpeg.length > MAX_JPEG || !jpeg.length) return 'failed';
      channel.send(JSON.stringify([id, jpeg.length]));
      for (let i = 0; i < jpeg.length; i += chunkSize) channel.send(jpeg.slice(i, i + chunkSize));
      return 'sent';
    },
    async read(id) {
      if (complete?.id !== id && channel?.readyState !== 'closed') await new Promise(resolve => {
        const timer = setTimeout(() => finish(), 700);
        function finish() { clearTimeout(timer); waiter = undefined; resolve(); }
        waiter = { id, finish };
      });
      if (complete?.id !== id) return null;
      const { jpeg } = complete;
      complete = undefined;
      return jpeg;
    },
  };
}

async function openRtc(chrome) {
  const { browserContextId } = await chrome.send('Target.createBrowserContext', { disposeOnDetach: true });
  const close = () => chrome.send('Target.disposeBrowserContext', { browserContextId });
  try {
    const { targetId } = await chrome.send('Target.createTarget', { url: 'about:blank', browserContextId, background: true });
    const { sessionId } = await chrome.send('Target.attachToTarget', { targetId, flatten: true });
    const { frameTree } = await chrome.send('Page.getFrameTree', {}, sessionId);
    const { executionContextId: contextId } = await chrome.send('Page.createIsolatedWorld', {
      frameId: frameTree.frame.id, worldName: 'ddg-trusted-rtc',
    }, sessionId);
    const evaluate = async expression => {
      const { result, exceptionDetails } = await chrome.send('Runtime.evaluate', {
        expression, contextId, awaitPromise: true, returnByValue: true,
      }, sessionId);
      if (exceptionDetails) throw new Error('RTC operation failed');
      return result.value;
    };
    await evaluate(`(${installRtc})(${MAX_JPEG})`);
    return { close, call: (method, ...args) => evaluate(`ddgRtc.${method}(...${JSON.stringify(args)})`) };
  } catch (error) {
    await close();
    throw error;
  }
}

let started = false;
async function main() {
  const [mode, profile, ...extra] = process.argv.slice(2);
  const host = mode === '--host' && !!profile && !extra.length;
  if (!host && (mode !== '--receiver' || profile !== undefined)) throw new Error('Invalid browser worker mode');
  const abort = new AbortController();
  const { stdin, stdout } = process;
  const end = () => abort.abort();
  stdin.once('end', end);
  stdin.once('error', end);
  stdout.once('error', end);
  process.once('SIGTERM', end);
  process.once('SIGINT', end);
  abort.signal.addEventListener('abort', () => stdin.destroy(), { once: true });
  const chrome = await launchChrome({ signal: abort.signal, profileDir: host ? profile : undefined });
  void chrome.disconnected.then(end);
  // Spontaneous {stream} records share the reply writer's stdout FIFO and never enter RTC.
  const view = host ? createEmbeddedView(stdout, { host: true, pooled: true }) : undefined;
  let rtc, answered, connectUntil;
  async function stopRtc() {
    const old = rtc;
    rtc = answered = undefined;
    if (old) await old.close().catch(error => { end(); throw error; });
  }
  async function request(record, length) {
    if (host && exact(record, 'observe') && length <= MAX_VIEW_CONTROL) {
      if (!exact(record.observe, 'target', 'request')) return failure;
      const result = await view.requestObservation(record.observe);
      return { view: { result } };
    }
    if (host && exact(record, 'annotation') && length <= MAX_VIEW_CONTROL) {
      const { annotation } = record;
      if (!exact(annotation, 'captureId', 'action', 'verify', 'owner') || !captureId(annotation.captureId) ||
          typeof annotation.owner !== 'string' || !/^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/.test(annotation.owner) ||
          typeof annotation.verify !== 'boolean') return failure;
      const reply = await view.requestAnnotation(annotation);
      return { view: { annotation: reply } };
    }
    if (host && exact(record, 'view') && length <= MAX_VIEW_CONTROL) {
      const frame = await view.request(record.view);
      if (!frame) return {};
      if (rtc && answered && frame.jpeg && frame.captureId !== undefined) {
        let sent;
        try { sent = await rtc.call('send', frame.captureId, frame.jpeg); } catch { /* fall back inline */ }
        if (sent === 'sent') return { view: { ...frame, jpeg: '' }, rtc: true };
        if (sent !== 'connecting' || performance.now() >= connectUntil) await stopRtc();
      }
      return { view: frame };
    }
    switch (record?.rtc) {
      case 'offer':
      case 'accept': {
        const method = host ? 'offer' : 'accept';
        if (record.rtc !== method || !(host ? exact(record, 'rtc') : exact(record, 'rtc', 'sdp') && validSdp(record.sdp))) break;
        await stopRtc();
        rtc = await openRtc(chrome);
        try {
          const sdp = await rtc.call(method, ...(host ? [] : [record.sdp]));
          if (!validSdp(sdp)) throw new Error('Invalid local RTC description');
          return { sdp };
        } catch (error) {
          await stopRtc();
          throw error;
        }
      }
      case 'answer':
        if (!host || !rtc || answered || !exact(record, 'rtc', 'sdp') || !validSdp(record.sdp)) break;
        try {
          await rtc.call('answer', record.sdp);
          answered = true;
          connectUntil = performance.now() + 3000;
          return {};
        } catch (error) {
          await stopRtc();
          throw error;
        }
      case 'stop':
        if (!host || !exact(record, 'rtc')) break;
        await stopRtc();
        return {};
      case 'read': {
        if (host || !rtc || !exact(record, 'rtc', 'captureId') || !captureId(record.captureId)) break;
        const timeout = new AbortController();
        try {
          const jpeg = await Promise.race([rtc.call('read', record.captureId), delay(850, undefined, { signal: timeout.signal })]);
          if (typeof jpeg === 'string' && jpeg.length <= MAX_JPEG && jpeg.startsWith('/9j/') &&
              /^[A-Za-z0-9+/]+={0,2}$/.test(jpeg) && jpeg.length % 4 === 0) {
            const tail = Buffer.from(jpeg.slice(-8), 'base64');
            if (tail.at(-2) === 0xff && tail.at(-1) === 0xd9) return { jpeg };
          }
        } catch { /* any failed read retires this peer */ }
        finally { timeout.abort(); }
        // Invalidate the peer synchronously; cleanup must not extend the read deadline.
        void stopRtc().catch(end);
        break;
      }
    }
    return failure;
  }
  const reply = value => new Promise((resolve, reject) => {
    stdout.write(JSON.stringify(value) + '\n', error => error ? reject(error) : resolve());
  });
  try {
    if (host) {
      const { targetInfos } = await chrome.send('Target.getTargets');
      const initial = targetInfos.find(info => info.type === 'page' && info.url === 'about:blank') ??
        await chrome.send('Target.createTarget', { url: 'about:blank' });
      await chrome.send('Target.setDiscoverTargets', { discover: true });
      view.start(chrome, initial.targetId);
    }
    await reply({ ready: true });
    started = true;
    stdin.setEncoding('utf8');
    let lines = [];
    const parse = controlLines(() => MAX_SDP * 2, line => { lines.push(line); }, () => { lines.push(null); });
    for await (const chunk of stdin) {
      parse(chunk);
      for (const line of lines) {
        if (abort.signal.aborted) break;
        let response = failure;
        try { if (line !== null) response = await request(JSON.parse(line), Buffer.byteLength(line) + 1); } catch { /* no CDP, URL or SDP errors on the wire */ }
        if (!abort.signal.aborted) await reply(response);
      }
      lines = [];
    }
  } catch (error) {
    if (!abort.signal.aborted) throw error;
  } finally {
    end();
    view?.close();
    await chrome.close();
  }
}

try { await main(); } catch {
  if (!started && !process.stdout.destroyed) process.stdout.write(JSON.stringify(failure) + '\n');
  process.exitCode = 1;
}
