import { createConnection } from 'node:net';

const ACK_TIMEOUT_MS = 35_000;

// The trusted launcher owns this bootstrap and its lifetime. Only sdk is exposed to consumers.
export function createServiceBridge({ bridgePort, token, services }) {
  if (!Number.isInteger(bridgePort) || bridgePort < 1 || bridgePort > 65535 ||
      typeof token !== 'string' || !/^[0-9a-f]{64}$/.test(token) || !Array.isArray(services)) {
    throw new Error('Invalid service bridge configuration');
  }
  const catalog = new Map();
  const usedIds = new Set();
  const usedPorts = new Set();
  let closed = false;
  const sockets = new Map();

  function grant({ serviceId, protocol, port }) {
    if (closed || typeof serviceId !== 'string' || !/^svc_[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/.test(serviceId) ||
        protocol !== 'tcp' || !Number.isInteger(port) || port < 1 || port > 65535 ||
        usedIds.has(serviceId) || usedPorts.has(port)) throw new Error('Invalid approved service catalog');
    catalog.set(serviceId, { serviceId, protocol, port });
    usedIds.add(serviceId);
    usedPorts.add(port);
  }
  for (const service of services) grant(service);

  async function connect(request) {
    if (!request || typeof request !== 'object' || ![null, Object.prototype].includes(Object.getPrototypeOf(request)) ||
        Reflect.ownKeys(request).length !== 1 || !Object.hasOwn(request, 'serviceId')) {
      throw new Error('Expected only { serviceId }');
    }
    const { serviceId } = request;
    if (closed || !catalog.has(serviceId)) throw new Error('Service unavailable');
    const socket = createConnection({ host: '127.0.0.1', port: bridgePort });
    sockets.set(socket, serviceId);
    socket.on('error', () => {});
    socket.once('close', () => sockets.delete(socket));
    socket.once('connect', () => socket.write(JSON.stringify({ token, serviceId }) + '\n'));
    await new Promise((resolve, reject) => {
      const deadline = setTimeout(failed, ACK_TIMEOUT_MS).unref();
      function finish(ok) {
        clearTimeout(deadline);
        socket.off('close', failed);
        socket.off('readable', readAck);
        if (ok) resolve();
        else {
          socket.destroy();
          reject(new Error('Service bridge refused or disconnected'));
        }
      }
      function failed() { finish(false); }
      function readAck() {
        const ack = socket.read(1);
        if (ack) finish(ack[0] === 1);
      }
      socket.once('close', failed);
      socket.on('readable', readAck);
    });
    if (socket.destroyed || closed || !catalog.has(serviceId)) throw new Error('Service unavailable');
    return socket;
  }

  return {
    sdk: Object.freeze({
      list: () => closed ? [] : [...catalog.values()].map(service => ({ ...service })),
      connect,
    }),
    grant,
    revoke(serviceId) {
      if (!catalog.delete(serviceId)) return;
      for (const [socket, id] of sockets) if (id === serviceId) socket.destroy();
    },
    close() {
      closed = true;
      for (const socket of sockets.keys()) socket.destroy();
    },
  };
}
