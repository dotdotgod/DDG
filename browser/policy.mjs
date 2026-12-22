const meshHosts = new Set(['localhost', '127.0.0.1']);
const serviceIdPattern = /^svc_[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/;

function tcpCatalog(services) {
  if (!Array.isArray(services)) return;
  const ids = new Set();
  const tcp = new Map();
  for (let i = 0, length = services.length; i < length; i++) {
    const service = services[i];
    if (service === null || typeof service !== 'object') return;
    const { port, serviceId, protocol } = service;
    if (!Number.isInteger(port) || port < 1 || port > 65535 ||
        typeof serviceId !== 'string' || !serviceIdPattern.test(serviceId) || ids.has(serviceId) ||
        (protocol !== 'tcp' && protocol !== 'udp')) return;
    ids.add(serviceId);
    if (protocol === 'tcp') {
      if (tcp.has(port)) return;
      tcp.set(port, serviceId);
    }
  }
  return tcp;
}

function resolveRoute(rawUrl, options, boundRemote) {
  if (typeof rawUrl !== 'string' || /[\x00-\x20\x7f\\]/.test(rawUrl)) return { action: 'deny' };
  const authority = /^(?:https?|wss?):\/\/([^/?#]+)/i.exec(rawUrl)?.[1];
  if (!authority || authority.includes('@')) return { action: 'deny' };

  try {
    const url = new URL(rawUrl);
    if (url.port === '0') return { action: 'deny' };
    if (options === null || typeof options !== 'object') return { action: 'deny' };
    const { remote } = options;
    if (typeof remote !== 'boolean' || (boundRemote !== undefined && remote !== boundRemote)) return { action: 'deny' };
    if (!remote) return { action: 'direct' };

    const { hostname } = url;
    if (meshHosts.has(hostname)) {
      // URL parsing can turn alternate spellings into an allowlisted host.
      if (authority.split(':', 1)[0] !== hostname || options.connected !== true) return { action: 'deny' };
      const effectivePort = url.port ? Number(url.port) : (url.protocol === 'https:' || url.protocol === 'wss:' ? 443 : 80);
      const tcp = tcpCatalog(options.services);
      const serviceId = tcp?.get(effectivePort);
      return serviceId ? { action: 'mesh', serviceId, port: effectivePort, tcp } : { action: 'deny' };
    }

    if (/(^|\.)localhost\.?$/.test(hostname) || hostname.startsWith('127.') ||
        hostname === '0.0.0.0' || hostname === '[::]' || hostname === '[::1]' ||
        /^\[::ffff:(?:7f[0-9a-f]{2}:[0-9a-f]+|0:0)\]$/.test(hostname)) return { action: 'deny' };
    return { action: 'direct' };
  } catch {
    return { action: 'deny' };
  }
}

export function route(rawUrl, options) {
  const { action, serviceId } = resolveRoute(rawUrl, options);
  return action === 'mesh' ? { action, serviceId } : { action };
}

function selectPins(selected, companionServiceIds) {
  if (selected.action !== 'mesh' || !Array.isArray(companionServiceIds)) return;
  const requested = new Set([selected.serviceId]);
  for (let i = 0, length = companionServiceIds.length; i < length; i++) {
    requested.add(companionServiceIds[i]);
  }
  const pins = new Map();
  for (const [port, id] of selected.tcp) {
    if (requested.delete(id)) pins.set(port, id);
  }
  if (requested.size === 0) return pins;
}

// Bind only on explicit selection, then pass fresh parent-scoped options per request and redirect.
export function bindRoute(selectedUrl, options, companionServiceIds = []) {
  let remote;
  let pins;
  try {
    remote = options?.remote;
    if (typeof remote !== 'boolean') return () => ({ action: 'deny' });
    pins = selectPins(resolveRoute(selectedUrl, options, remote), companionServiceIds);
  } catch {
    if (typeof remote !== 'boolean') return () => ({ action: 'deny' });
  }
  return (rawUrl, currentOptions) => {
    const { action, serviceId, port } = resolveRoute(rawUrl, currentOptions, remote);
    if (action !== 'mesh') return { action };
    return pins?.get(port) === serviceId ? { action, serviceId } : { action: 'deny' };
  };
}
