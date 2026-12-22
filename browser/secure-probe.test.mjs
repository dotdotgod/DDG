import assert from 'node:assert/strict';
import test from 'node:test';
import { probeSecureTraffic } from './test/secure-probe.mjs';

test('real Chromium CONNECT does not imply CDP approval of TLS requests', { timeout: 30_000 }, async t => {
  const result = await probeSecureTraffic();
  t.diagnostic(JSON.stringify(result));
  const { authority, devOrigin, wss, https, wssUrl, httpsUrl, wssResult, httpsResult } = result;
  assert.equal(devOrigin, 'http://' + authority);
  assert.equal(wssResult, 'denied');
  assert.equal(httpsResult, 'denied');
  const connect = events => events.findIndex(entry => entry.event === 'CONNECT' && entry.authority === authority);
  assert.notEqual(connect(wss), -1);
  assert.ok(wss.some(entry => entry.event === 'Network.webSocketCreated' && entry.url === wssUrl));
  assert.ok(!wss.some(entry => entry.event === 'Fetch.requestPaused' && entry.url === wssUrl));
  const paused = https.findIndex(entry => entry.event === 'Fetch.requestPaused' && entry.url === httpsUrl);
  assert.ok(paused >= 0 && paused < connect(https));
});
