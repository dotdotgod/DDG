import { createHash } from 'node:crypto';
import { once } from 'node:events';
import { createServer } from 'node:http';
import { pathToFileURL } from 'node:url';

const MAX_INBOUND = 256;
const LATENCY_SAMPLES = 12;

export async function startTwin(marker, port = 0, report = () => {}) {
  if (!/^(LOCAL|REMOTE|REMOTE-A|REMOTE-B)$/.test(marker) ||
      !Number.isInteger(port) || port < 0 || port > 65535) {
    throw new Error('Usage: node test/service-twin.mjs LOCAL|REMOTE PORT');
  }
  let httpHits = 0;
  let wsHits = 0;
  const peers = new Set();
  const stats = () => ({ httpHits, wsHits, activeWs: peers.size });
  const status = () => report(`${marker} HTTP=${httpHits} WS=${wsHits} activeWS=${peers.size}`);
  const server = createServer((req, res) => {
    httpHits++;
    status();
    res.setHeader('Cache-Control', 'no-store');
    if (req.url === '/state') {
      const cookie = /(?:^|;\s*)twin=(LOCAL|REMOTE(?:-[AB])?)(?:;|$)/.exec(req.headers.cookie ?? '')?.[1] ?? null;
      return res.writeHead(200, { 'Content-Type': 'application/json' }).end(JSON.stringify({ marker, cookie }));
    }
    if (req.url !== '/' && req.url !== '/settings') return res.writeHead(404).end();
    res.writeHead(200, { 'Content-Type': 'text/html; charset=utf-8' }).end(`<!doctype html>
      <title>${marker} service twin</title>
      <h1>${marker}</h1>
      <button id="settings">SPA settings</button>
      <p id="route"></p><p id="api">API: waiting</p><p id="hmr">HMR: waiting</p>
      <button id="latency" type="button">Check HTTP latency (${LATENCY_SAMPLES} requests)</button>
      <p id="latency-result" role="status">Not measured</p>
      <script>
        const showRoute = () => document.querySelector('#route').textContent = location.pathname;
        window.readState = async () => {
          const res = await fetch('/state', { cache: 'no-store' });
          if (!res.ok) throw new Error('API unavailable');
          return res.json();
        };
        async function refresh() {
          showRoute();
          const api = document.querySelector('#api');
          try { api.textContent = 'API: ' + (await readState()).marker; }
          catch { api.textContent = 'API: failed'; }
        }
        document.querySelector('#settings').onclick = () => { history.pushState(null, '', '/settings'); refresh(); };
        window.onpopstate = refresh;
        const latency = document.querySelector('#latency');
        const latencyResult = document.querySelector('#latency-result');
        latency.onclick = async event => {
          if (!event.isTrusted || latency.disabled) return;
          latency.disabled = true;
          latencyResult.textContent = 'Measuring…';
          const samples = [];
          try {
            for (let i = 0; i < ${LATENCY_SAMPLES}; i++) {
              const start = performance.now();
              const res = await fetch('/state', { cache: 'no-store', mode: 'same-origin', redirect: 'error', signal: AbortSignal.timeout(5000) });
              if (!res.ok) throw new Error('HTTP ' + res.status);
              if ((await res.json()).marker !== ${JSON.stringify(marker)}) throw new Error('marker mismatch');
              samples.push(performance.now() - start);
            }
            samples.sort((a, b) => a - b);
            const percentile = p => samples[Math.ceil(p * samples.length) - 1].toFixed(1);
            latencyResult.textContent = '${marker}: ${LATENCY_SAMPLES}/${LATENCY_SAMPLES} verified · p50 ' + percentile(0.5) + ' ms · p95 ' + percentile(0.95) + ' ms';
          } catch (error) {
            latencyResult.textContent = '${marker}: ' + samples.length + '/${LATENCY_SAMPLES} verified · failed (' + error.message + ')';
          } finally {
            latency.disabled = false;
          }
        };
        const ws = new WebSocket('ws://' + location.host + '/hmr');
        window.hmrCount = 0;
        const hmr = document.querySelector('#hmr');
        ws.onmessage = ({ data }) => { hmr.textContent = 'HMR: ' + data + ' #' + (++window.hmrCount); };
        ws.onclose = () => { hmr.textContent = 'HMR: disconnected'; };
        refresh();
      </script>`);
  });
  server.on('upgrade', (req, socket, head) => {
    wsHits++;
    if (req.url !== '/hmr' || req.headers.upgrade?.toLowerCase() !== 'websocket' || !req.headers['sec-websocket-key']) {
      status();
      return socket.destroy();
    }
    const accept = createHash('sha1').update(req.headers['sec-websocket-key'] + '258EAFA5-E914-47DA-95CA-C5AB0DC85B11').digest('base64');
    peers.add(socket);
    status();
    socket.on('error', () => socket.destroy());
    socket.once('end', () => socket.destroy());
    socket.write('HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: ' + accept + '\r\n\r\n');
    // shortcut: sends text and only handles short inbound frames for close; use a WebSocket library if clients need bidirectional messages.
    const text = Buffer.from(marker);
    const frame = Buffer.concat([Buffer.from([0x81, text.length]), text]);
    const updates = setInterval(() => socket.write(frame), 250);
    let pending = Buffer.alloc(0);
    function readFrames(chunk) {
      let buf = pending.length ? Buffer.concat([pending, chunk]) : chunk;
      while (buf.length >= 2) {
        const length = buf[1] & 0x7f;
        if (!(buf[1] & 0x80) || length > 125) {
          clearInterval(updates);
          return socket.destroy();
        }
        const frameLength = 6 + length;
        if (buf.length < frameLength) break;
        if ((buf[0] & 0x8f) === 0x88) {
          clearInterval(updates);
          socket.off('data', readFrames);
          socket.end(Buffer.from([0x88, 0x00]));
          const fallback = setTimeout(() => socket.destroy(), 250).unref();
          socket.once('close', () => clearTimeout(fallback));
          return;
        }
        buf = buf.subarray(frameLength);
      }
      if (buf.length > MAX_INBOUND) {
        clearInterval(updates);
        return socket.destroy();
      }
      pending = Buffer.from(buf);
    }
    socket.once('close', () => { clearInterval(updates); peers.delete(socket); status(); });
    socket.on('data', readFrames);
    if (head.length) readFrames(head);
  });
  server.listen(port, '127.0.0.1');
  await once(server, 'listening');
  return {
    port: server.address().port,
    stats,
    async close() {
      for (const socket of peers) socket.destroy();
      await new Promise((resolve, reject) => server.close(error => error ? reject(error) : resolve()));
    },
  };
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const [, , marker, port] = process.argv;
  const twin = await startTwin(marker, Number(port), console.log);
  console.log(`${marker} listening on http://127.0.0.1:${twin.port}/ — HTTP=0 WS=0 activeWS=0`);
  for (const signal of ['SIGINT', 'SIGTERM']) process.once(signal, async () => {
    await twin.close();
    const { httpHits, wsHits, activeWs } = twin.stats();
    console.log(`${marker} final HTTP=${httpHits} WS=${wsHits} activeWS=${activeWs}`);
  });
}
