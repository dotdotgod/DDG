import { once } from 'node:events';
import { createServer } from 'node:http';
import { launchChrome } from '../runtime.mjs';

// The proxy itself serves the controlled HTTP origin. It never dials anything,
// including for browser background traffic, and never establishes a TLS tunnel.
export async function probeSecureTraffic() {
  const timeline = [];
  const sockets = new Set();
  let authority, chrome;
  const proxy = createServer((req, res) => {
    if (req.method === 'GET' && req.url === 'http://' + authority + '/dev') {
      res.writeHead(200, { 'Content-Type': 'text/html' }).end('<!doctype html><title>DDG TLS probe</title>');
    } else res.writeHead(403).end();
  });
  proxy.on('connection', socket => {
    sockets.add(socket);
    socket.once('close', () => sockets.delete(socket));
    socket.on('error', () => socket.destroy());
  });
  proxy.on('connect', (req, socket) => {
    if (req.url === authority) timeline.push({ event: 'CONNECT', authority: req.url });
    socket.end('HTTP/1.1 403 Forbidden\r\nConnection: close\r\nContent-Length: 0\r\n\r\n');
  });
  try {
    proxy.listen(0, '127.0.0.1');
    await once(proxy, 'listening');
    authority = '127.0.0.1:' + proxy.address().port;
    chrome = await launchChrome({ proxyUrl: 'http://' + authority });
    const { send, onEvent } = chrome;
    const { product } = await send('Browser.getVersion');
    const { targetInfos } = await send('Target.getTargets');
    const { targetId } = targetInfos.find(target => target.type === 'page');
    const { sessionId } = await send('Target.attachToTarget', { targetId, flatten: true });
    const { promise: cdpError, reject: failed } = Promise.withResolvers();
    onEvent((method, params, session) => {
      if (session !== sessionId) return;
      if (method === 'Network.webSocketCreated') timeline.push({ event: method, url: params.url });
      if (method !== 'Fetch.requestPaused') return;
      timeline.push({ event: method, url: params.request.url });
      send('Fetch.continueRequest', { requestId: params.requestId }, sessionId).catch(failed);
    });
    async function measure() {
      await send('Network.enable', {}, sessionId);
      await send('Fetch.enable', {}, sessionId);
      const origin = 'http://' + authority;
      await send('Page.navigate', { url: origin + '/dev' }, sessionId);
      const evaluate = async expression => {
        const { result, exceptionDetails } = await send('Runtime.evaluate', {
          expression, awaitPromise: true, returnByValue: true,
        }, sessionId);
        if (exceptionDetails) throw new Error('TLS probe page script failed');
        return result.value;
      };
      const devOrigin = await evaluate('location.origin');
      if (devOrigin !== origin) throw new Error('TLS probe did not reach controlled dev origin');
      const wssUrl = 'wss://' + authority + '/hmr';
      const httpsUrl = 'https://' + authority + '/api';
      const wssStart = timeline.length;
      const wssResult = await evaluate(`new Promise(resolve => {
        const ws = new WebSocket(${JSON.stringify(wssUrl)});
        ws.onerror = () => resolve('denied');
        ws.onopen = () => { ws.close(); resolve('opened'); };
      })`);
      const httpsStart = timeline.length;
      const httpsResult = await evaluate(`fetch(${JSON.stringify(httpsUrl)}).then(() => 'opened', () => 'denied')`);
      return { product, devOrigin, authority, wssUrl, httpsUrl, wssResult, httpsResult,
        wss: timeline.slice(wssStart, httpsStart), https: timeline.slice(httpsStart) };
    }
    return await Promise.race([measure(), cdpError]);
  } finally {
    try {
      await chrome?.close();
    } finally {
      for (const socket of sockets) socket.destroy();
      if (proxy.listening) await new Promise(resolve => proxy.close(resolve));
    }
  }
}
