import { randomBytes, timingSafeEqual } from 'node:crypto';
import { lookup } from 'node:dns/promises';
import { Agent, createServer, request } from 'node:http';
import { BlockList, createConnection, isIP } from 'node:net';
import { once } from 'node:events';
import { bindRoute } from './policy.mjs';

const ipv4Reserved = new BlockList();
for (const [ip, bits] of [
  ['0.0.0.0', 8], ['10.0.0.0', 8], ['100.64.0.0', 10], ['127.0.0.0', 8], ['169.254.0.0', 16],
  ['172.16.0.0', 12], ['192.0.0.0', 24], ['192.0.2.0', 24], ['192.88.99.0', 24], ['192.168.0.0', 16],
  ['198.18.0.0', 15], ['198.51.100.0', 24], ['203.0.113.0', 24], ['224.0.0.0', 3],
]) ipv4Reserved.addSubnet(ip, bits);
const ipv6Global = new BlockList();
ipv6Global.addSubnet('2000::', 3, 'ipv6');
const ipv6Reserved = new BlockList();
for (const [ip, bits] of [['2001::', 23], ['2001:db8::', 32], ['2002::', 16], ['3fff::', 20]]) {
  ipv6Reserved.addSubnet(ip, bits, 'ipv6');
}

export function isPublicAddress(address) {
  switch (isIP(address)) {
    case 4: return !ipv4Reserved.check(address);
    case 6: return !address.includes('%') && ipv6Global.check(address, 'ipv6') && !ipv6Reserved.check(address, 'ipv6');
    default: return false;
  }
}

const hopHeaders = ['connection', 'proxy-connection', 'proxy-authorization', 'proxy-authenticate',
  'keep-alive', 'te', 'trailer', 'transfer-encoding', 'upgrade'];
function relayHeaders(headers, upgrade = false) {
  const result = { ...headers };
  for (const key of [...hopHeaders, ...(headers.connection ?? '').toLowerCase().split(/\s*,\s*/)]) delete result[key];
  if (upgrade) Object.assign(result, { connection: 'Upgrade', upgrade: 'websocket' });
  return result;
}

const realm = 'DDG Service Browser';
const challenge = `Basic realm="${realm}"`;

// The fixed proxy uses the same policy for HTTP, Upgrade, and each new CONNECT.
export async function startServiceProxy({ sdk, url, resolve = lookup, dial = createConnection, pins = sdk.list(),
  bound = bindRoute(url, { remote: true, connected: true, services: pins }, pins.map(service => service.serviceId)),
}) {
  let connected = true;
  const options = () => ({ remote: true, connected, services: sdk.list() });
  const username = 'ddg';
  const password = randomBytes(32).toString('hex');
  const expected = Buffer.from(`Basic ${Buffer.from(`${username}:${password}`).toString('base64')}`);
  const clients = new Set();
  const active = new Set();
  const meshSockets = new Map();
  const revoked = new Set();

  function track(socket, set) {
    set.add(socket);
    socket.once('close', () => set.delete(socket));
    socket.on('error', () => socket.destroy());
  }

  function trackMesh(socket, serviceId) {
    if (meshSockets.has(socket)) return;
    meshSockets.set(socket, serviceId);
    socket.once('close', () => meshSockets.delete(socket));
  }

  const wsTargets = new WeakMap();
  // Chromium tunnels even cleartext WebSockets. Parse only the inner WS handshake;
  // no remote socket exists until its plaintext Origin has been checked.
  const wsParser = createServer(req => req.socket.destroy());
  wsParser.on('clientError', (_error, socket) => socket.destroy());
  wsParser.on('connect', (_req, socket) => socket.destroy());
  wsParser.on('upgrade', (req, socket, head) => {
    const target = wsTargets.get(socket);
    if (req.headers.host !== target.host || !req.url.startsWith('/')) return socket.destroy();
    handle(req, socket, 'upgrade', head, `ws://${target.host}${req.url}`);
  });
  const server = createServer((req, res) => handle(req, res));
  server.on('connection', socket => track(socket, clients));
  server.on('upgrade', (req, socket, head) => handle(req, socket, 'upgrade', head));
  server.on('connect', (req, socket, head) => handle(req, socket, 'connect', head));
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  const { port } = server.address();
  const origin = `http://127.0.0.1:${port}`;

  function verifiedOrigin(req, mode) {
    const { origin, 'sec-fetch-site': site, 'sec-fetch-mode': fetchMode, 'sec-fetch-dest': dest } = req.headers;
    if (origin !== undefined && (!/^http:\/\/(localhost|127\.0\.0\.1)(:\d+)?$/.test(origin) ||
        bound(origin, options()).action !== 'mesh')) return false;
    if (site === 'cross-site') return false;
    if (mode === 'upgrade') return origin !== undefined;
    const referer = req.headers.referer;
    const meshReferer = referer !== undefined && bound(referer, options()).action === 'mesh';
    if (site === 'same-origin' || (site === 'same-site' && (origin !== undefined || meshReferer))) return true;
    return site === 'none' && fetchMode === 'navigate' && dest === 'document' &&
      (referer === undefined || meshReferer);
  }

  async function openPublic(target) {
    const host = target.hostname.replace(/^\[|\]$/g, '');
    if (/^(?:[^.]+\.)*(?:localhost|local|home\.arpa)\.?$/i.test(host)) return;
    const addresses = isIP(host) ? [{ address: host }] : await resolve(host, { all: true });
    if (!addresses.length || addresses.some(({ address }) => !isPublicAddress(address))) return;
    if (!connected) return;
    // Pin the checked addresses to the socket; never perform a second DNS lookup.
    const socket = dial({ host, port: Number(target.port || (target.protocol === 'https:' ? 443 : 80)),
      autoSelectFamily: true, lookup: (_host, opts, cb) => opts.all ? cb(null, addresses) :
        cb(null, addresses[0].address, isIP(addresses[0].address)) });
    track(socket, active);
    await once(socket, 'connect');
    return socket;
  }

  async function handle(req, out, mode, head, innerUrl) {
    const client = req.socket;
    function reply(code, reason, headers = {}) {
      if (out.destroyed) return;
      if (!mode) {
        out.writeHead(code, { connection: 'close', ...headers });
        out.end();
      } else {
        out.end(`HTTP/1.1 ${code} ${reason}\r\nConnection: close\r\n${Object.entries(headers)
          .map(([key, value]) => `${key}: ${value}\r\n`).join('')}Content-Length: 0\r\n\r\n`);
      }
    }
    const auth = Buffer.from(req.headers['proxy-authorization'] ?? '');
    if (!innerUrl && (auth.length !== expected.length || !timingSafeEqual(auth, expected))) {
      return reply(407, 'Proxy Authentication Required', { 'Proxy-Authenticate': challenge });
    }
    if (!connected) return reply(403, 'Forbidden');
    if (mode === 'connect' && !/^(?:\[[0-9a-f:.]+\]|[^:/?#@\[\]]+):[0-9]+$/i.test(req.url)) {
      return reply(403, 'Forbidden');
    }
    const raw = innerUrl ?? (mode === 'connect' ? `https://${req.url}/` : req.url);
    const route = bound(raw, options());
    if (route.action === 'deny' || (route.action === 'mesh' &&
        (revoked.has(route.serviceId) || (mode !== 'connect' && !verifiedOrigin(req, mode))))) {
      return reply(403, 'Forbidden');
    }
    let upstream;
    try {
      const target = new URL(raw);
      if (mode === 'connect' && route.action === 'mesh') {
        // CONNECT cannot verify the origin of TLS traffic. TLS is rejected by the HTTP parser.
        const wsUrl = `ws://${req.url}/`;
        if (bound(wsUrl, options()).serviceId !== route.serviceId) return reply(403, 'Forbidden');
        client.pause();
        trackMesh(client, route.serviceId);
        wsTargets.set(client, new URL(wsUrl));
        out.write('HTTP/1.1 200 Connection Established\r\n\r\n');
        if (head.length) client.unshift(head);
        wsParser.emit('connection', client);
        client.resume();
        return;
      }
      if (mode !== 'connect' && !['http:', ...(mode === 'upgrade' ? ['ws:'] : [])].includes(target.protocol)) {
        return reply(403, 'Forbidden');
      }
      if (mode === 'upgrade' && (req.method !== 'GET' || req.headers.upgrade?.toLowerCase() !== 'websocket')) {
        return reply(403, 'Forbidden');
      }
      upstream = route.action === 'mesh' ? await sdk.connect({ serviceId: route.serviceId }) : await openPublic(target);
      if (!upstream) return reply(403, 'Forbidden');
      if (!connected || client.destroyed || (route.action === 'mesh' &&
          (revoked.has(route.serviceId) || bound(raw, options()).serviceId !== route.serviceId || !verifiedOrigin(req, mode)))) {
        upstream.destroy();
        return reply(403, 'Forbidden');
      }
      if (route.action === 'mesh') {
        track(upstream, active);
        trackMesh(upstream, route.serviceId);
      }
      const destroyUpstream = () => upstream.destroy();
      client.once('close', destroyUpstream);
      upstream.once('close', () => client.removeListener('close', destroyUpstream));
      if (mode === 'connect') {
        out.write('HTTP/1.1 200 Connection Established\r\n\r\n');
        if (head.length) upstream.write(head);
        tunnel(out, upstream);
        return;
      }
      const headers = { ...relayHeaders(req.headers, mode === 'upgrade'), host: target.host };
      const agent = new Agent();
      agent.createConnection = () => upstream;
      const forward = request({ method: req.method, path: target.pathname + target.search, headers, agent });
      forward.once('error', () => out.headersSent ? out.destroy() : reply(502, 'Bad Gateway'));
      forward.once('response', response => {
        if (mode) {
          response.resume();
          reply(502, 'WebSocket Upgrade Failed');
        } else {
          out.writeHead(response.statusCode, relayHeaders(response.headers));
          response.once('error', () => out.destroy());
          response.pipe(out);
        }
      });
      forward.once('upgrade', (response, socket, upstreamHead) => {
        if (mode !== 'upgrade') return socket.destroy();
        if (response.statusCode !== 101 || response.headers.upgrade?.toLowerCase() !== 'websocket') {
          socket.destroy();
          return reply(502, 'WebSocket Upgrade Failed');
        }
        out.write('HTTP/1.1 101 Switching Protocols\r\n' + Object.entries(relayHeaders(response.headers, true))
          .map(([key, value]) => `${key}: ${value}\r\n`).join('') + '\r\n');
        if (upstreamHead.length) out.write(upstreamHead);
        if (head.length) socket.write(head);
        tunnel(out, socket);
      });
      if (mode) forward.end();
      else req.pipe(forward);
    } catch {
      upstream?.destroy();
      reply(502, 'Bad Gateway');
    }
  }

  return {
    origin, username, password, realm,
    revoke(serviceId) {
      if (!pins.some(pin => pin.serviceId === serviceId) || revoked.has(serviceId)) return;
      revoked.add(serviceId);
      for (const [socket, id] of meshSockets) if (serviceId === id) socket.destroy();
    },
    close() {
      if (!connected) return;
      connected = false;
      server.close();
      for (const socket of [...clients, ...active]) socket.destroy();
    },
  };
}

function tunnel(client, upstream) {
  upstream.once('close', () => client.destroy());
  client.pipe(upstream).pipe(client);
}
