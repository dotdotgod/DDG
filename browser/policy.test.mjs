import assert from 'node:assert/strict';
import { test } from 'node:test';
import { bindRoute, route } from './policy.mjs';

const id = n => `svc_00000000-0000-4000-8000-${String(n).padStart(12, '0')}`;
const service = (port, n, protocol = 'tcp') => ({ port, serviceId: id(n), protocol });
const devUrl = 'http://localhost:3000/dashboard';
const publicUrl = 'https://example.com';
const remote = { remote: true, connected: true, services: [service(80, 1), service(443, 2), service(3000, 3)] };
const local = { remote: false };
const direct = { action: 'direct' };
const deny = { action: 'deny' };
const mesh = n => ({ action: 'mesh', serviceId: id(n) });

function expectRoutes(urls, options, expected) {
  for (const url of urls) assert.deepEqual(route(url, options), expected, String(url));
}

test('remote exact hosts return only the service ID for the effective TCP port', () => {
  expectRoutes([devUrl], remote, mesh(3));
  expectRoutes(['http://localhost', 'ws://127.0.0.1:80/hmr'], remote, mesh(1));
  expectRoutes(['https://127.0.0.1/path', 'wss://localhost:443/socket'], remote, mesh(2));
  expectRoutes([devUrl], { ...remote, services: [service(3000, 4, 'udp'), ...remote.services] }, mesh(3));
});

test('unverified, disconnected, UDP-only, and removed services never fall back to direct', () => {
  expectRoutes(['http://localhost:8080', 'wss://127.0.0.1:5173'], remote, deny);
  for (const overrides of [
    { connected: false }, { connected: 1 }, { connected: undefined },
    { services: [service(3000, 3, 'udp')] }, { services: remote.services.slice(0, 2) },
    { services: [], ports: [3000] },
  ]) expectRoutes([devUrl], { ...remote, ...overrides }, deny);
  expectRoutes([devUrl], { remote: true, connected: true, ports: [3000] }, deny);
});

test('existing bindings deny removal and same-port replacement until explicit reselection', () => {
  const bound = bindRoute(devUrl, remote);
  const removed = { ...remote, services: remote.services.slice(0, 2) };
  const replacement = { ...remote, services: [...removed.services, service(3000, 4)] };
  const socket = 'ws://127.0.0.1:3000/hmr';
  assert.deepEqual(bound(socket, remote), mesh(3));
  assert.deepEqual(bound('http://localhost', remote), deny);
  assert.deepEqual(bound(socket, removed), deny);
  assert.deepEqual(route(socket, replacement), mesh(4));
  assert.deepEqual(bound(socket, replacement), deny);
  assert.deepEqual(bound(publicUrl, replacement), direct);
  assert.deepEqual(bindRoute(devUrl, replacement)(socket, replacement), mesh(4));
  assert.deepEqual(bindRoute(devUrl, removed)(socket, replacement), deny);
  assert.deepEqual(bound(socket, replacement), deny);
});

test('bindings fail closed across a parent mode switch without changing direct browsing on disconnect', () => {
  const bound = bindRoute(devUrl, remote);
  assert.deepEqual(route(devUrl, local), direct);
  for (const url of [devUrl, 'http://127.0.0.1:3000', 'http://[::1]', publicUrl]) {
    assert.deepEqual(bound(url, local), deny);
  }
  const disconnected = { remote: true, connected: false };
  assert.deepEqual(bound(devUrl, disconnected), deny);
  assert.deepEqual(bound(publicUrl, disconnected), direct);
  assert.deepEqual(bindRoute(devUrl, local)(devUrl, remote), deny);
  assert.deepEqual(bindRoute(devUrl, {})(publicUrl, remote), deny);
});

test('explicit companions are scoped to their original TCP ports and service IDs', () => {
  const hmr = 'ws://127.0.0.1:5173/hmr';
  const api = 'http://localhost:8080/api';
  const services = [...remote.services, service(5173, 4), service(8080, 5)];
  const options = { ...remote, services };
  const companions = [id(4), id(5)];
  const bound = bindRoute(devUrl, options, companions);
  companions.push(id(1));
  assert.deepEqual(bindRoute(devUrl, options)(hmr, options), deny);
  assert.deepEqual(bound(devUrl, options), mesh(3));
  assert.deepEqual(bound(hmr, options), mesh(4));
  assert.deepEqual(bound(api, options), mesh(5));
  assert.deepEqual(bound('http://localhost', options), deny);

  const removed = { ...options, services: services.filter(s => s.port !== 5173) };
  const replaced = { ...options, services: [...removed.services, service(5173, 6)] };
  const moved = { ...options, services: [...removed.services, service(5174, 4)] };
  const swapped = { ...remote, services: [...remote.services, service(5173, 5), service(8080, 4)] };
  for (const current of [removed, replaced, moved, swapped]) {
    assert.deepEqual(bound(hmr, current), deny);
    assert.deepEqual(bound(devUrl, current), mesh(3));
  }
  assert.deepEqual(bound('ws://localhost:5174/hmr', moved), deny);
  assert.deepEqual(bound(api, replaced), mesh(5));
  assert.deepEqual(bindRoute(devUrl, replaced, [id(6), id(5)])(hmr, replaced), mesh(6));
});

test('stale, UDP-only, and malformed companion selections grant no Mesh routes', () => {
  const initial = { ...remote, services: [...remote.services, service(5173, 4, 'udp')] };
  const later = { ...remote, services: [...remote.services, service(5173, 4), service(8080, 5)] };
  for (const ids of [[id(1), id(5)], [id(4)], [80], id(1), null]) {
    const bound = bindRoute(devUrl, initial, ids);
    for (const url of [devUrl, 'ws://localhost:5173/hmr', 'http://localhost:8080/api', 'http://localhost']) {
      assert.deepEqual(bound(url, later), deny);
    }
    assert.deepEqual(bound(publicUrl, { remote: true, connected: false }), direct);
  }
});

test('every entry must have a valid port, UUIDv4 service ID and explicit protocol; duplicates deny', () => {
  const valid = service(3000, 3);
  const other = service(4000, 4);
  const malformed = [
    null, 4000, {}, { port: 4000, serviceId: id(4) },
    ...[undefined, null, '4000', 0, -1, 65536, 1.5, NaN].map(port => ({ ...other, port })),
    ...[undefined, null, 'TCP', 'http'].map(protocol => ({ ...other, protocol })),
    ...[undefined, 4, '4000', 'svc_00000000-0000-1000-8000-000000000004',
      'svc_00000000-0000-4000-7000-000000000004', `${id(4)}\n`].map(serviceId => ({ ...other, serviceId })),
    service(3000, 4), service(4000, 3), service(4000, 3, 'udp'),
  ];
  for (const invalid of malformed) expectRoutes([devUrl], { ...remote, services: [valid, invalid] }, deny);
  expectRoutes([devUrl], { ...remote, services: [valid, ,] }, deny);
  expectRoutes([devUrl], { ...remote, services: [valid, service(4000, 4), service(4000, 5)] }, deny);
});

test('remote loopback and unspecified aliases are denied', () => {
  expectRoutes([
    'http://LOCALHOST', 'http://localhost.', 'http://app.localhost', 'http://app.localhost.',
    'http://%6cocalhost', 'http://127.0.0.1.', 'http://127.1',
    'http://2130706433', 'http://0x7f000001', 'http://0177.0.0.1', 'http://127.0.0.2',
    'http://[::1]', 'http://[0:0:0:0:0:0:0:1]', 'http://[::ffff:127.0.0.1]',
    'http://0.0.0.0', 'http://[::]', 'http://[::ffff:0.0.0.0]',
  ], remote, deny);
});

test('public destinations and local-parent browsing stay direct without a valid Mesh catalog', () => {
  const publicUrls = [publicUrl, 'http://example.com:8080', 'https://localhost.example.com',
    'ws://example.com/hmr', 'wss://example.com/socket', 'https://[2606:4700:4700::1111]'];
  expectRoutes(publicUrls, { remote: true, connected: false, services: [] }, direct);
  for (const services of [undefined, null, 3000, [null], [service(3000, 3), service(3000, 4)]]) {
    expectRoutes(publicUrls, { ...remote, services }, direct);
  }
  const unavailableRemote = { ...remote, get services() { throw new Error('catalog unavailable'); } };
  expectRoutes(publicUrls, unavailableRemote, direct);
  expectRoutes([devUrl], unavailableRemote, deny);
  expectRoutes([devUrl, 'ws://127.0.0.1:3000', 'http://[::1]', ...publicUrls], local, direct);
});

test('invalid remote flags deny even public browsing', () => {
  for (const options of [undefined, null, false, {}, { ...remote, remote: 'false' },
    { ...remote, remote: 1 }, { get remote() { throw new Error('remote unavailable'); } }]) {
    expectRoutes([devUrl, publicUrl], options, deny);
  }
});

test('port zero is always denied and service port bounds are inclusive', () => {
  for (const options of [remote, local]) {
    expectRoutes(['http://localhost:0', 'wss://example.com:000'], options, deny);
  }
  const bounds = { ...remote, services: [service(1, 1), service(65535, 2)] };
  expectRoutes(['http://localhost:1'], bounds, mesh(1));
  expectRoutes(['wss://127.0.0.1:65535'], bounds, mesh(2));
});

test('malformed URLs, unsupported schemes, and credentials are always denied', () => {
  for (const options of [remote, local]) {
    expectRoutes([
      null, 42, '', 'localhost:3000', '//example.com', 'http:example.com',
      'http:///example.com', 'http://', 'http://[::1', 'http://example.com:65536',
      'http://example.com:abc', ' http://example.com', 'http://local\thost',
      'http://example.com\\path', 'https://example.com/a b', 'https://example.com/\x7f',
      'ftp://example.com', 'file:///tmp/example', 'https://user:pass@example.com',
      'http://user@localhost', 'http://@example.com',
    ], options, deny);
  }
});
