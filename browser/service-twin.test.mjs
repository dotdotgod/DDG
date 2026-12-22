import assert from 'node:assert/strict';
import test from 'node:test';
import { setTimeout as delay } from 'node:timers/promises';
import { launchChrome } from './runtime.mjs';
import { startTwin } from './test/service-twin.mjs';

function page(send, sessionId) {
  const cdp = (method, params) => send(method, params, sessionId);
  async function evaluate(expression) {
    const { result, exceptionDetails } = await cdp('Runtime.evaluate', { expression, returnByValue: true, awaitPromise: true });
    assert.equal(exceptionDetails, undefined, result.description);
    return result.value;
  }
  async function click(selector) {
    const { x, y } = await evaluate(`(() => {
      const r = document.querySelector(${JSON.stringify(selector)}).getBoundingClientRect();
      return { x: r.x + r.width / 2, y: r.y + r.height / 2 };
    })()`);
    for (const type of ['mouseMoved', 'mousePressed', 'mouseReleased']) {
      await cdp('Input.dispatchMouseEvent', { type, x, y, button: 'left', clickCount: 1 });
    }
  }
  return { evaluate, click };
}

async function until(check) {
  const deadline = Date.now() + 6000;
  do {
    const value = await check();
    if (value) return value;
    await delay(25);
  } while (Date.now() < deadline);
  assert.fail('Expected fixture state did not arrive');
}

test('headless twin: API, HMR and manual HTTP latency', { timeout: 20_000 }, async t => {
  const twin = await startTwin('LOCAL');
  const chrome = await launchChrome();
  t.after(async () => {
    try { await chrome.close(); }
    finally { await twin.close(); }
  });
  const { send } = chrome;
  const { targetInfos } = await send('Target.getTargets');
  const { targetId } = targetInfos.find(target => target.type === 'page');
  const { sessionId } = await send('Target.attachToTarget', { targetId, flatten: true });
  const { errorText } = await send('Page.navigate', { url: `http://127.0.0.1:${twin.port}/` }, sessionId);
  assert.equal(errorText, undefined);
  const fixture = page(send, sessionId);
  const stateRequests = 'performance.getEntriesByName(location.origin + "/state", "resource")';
  await until(() => fixture.evaluate('document.querySelector("#api").textContent === "API: LOCAL" && window.hmrCount > 0'));
  assert.equal(await fixture.evaluate(`${stateRequests}.length`), 1);
  const latencyText = () => fixture.evaluate('document.querySelector("#latency-result").textContent');
  assert.equal(await latencyText(), 'Not measured');
  await fixture.evaluate('document.querySelector("#latency").click()');
  assert.equal(await latencyText(), 'Not measured');
  await send('Target.activateTarget', { targetId });
  await until(() => fixture.evaluate('document.hasFocus()'));
  await fixture.click('#latency');
  const result = await until(async () => (await latencyText()).match(/^LOCAL: 12\/12 verified · p50 ([\d.]+) ms · p95 ([\d.]+) ms$/));
  assert.ok(Number(result[1]) >= 0 && Number(result[1]) <= Number(result[2]));
  const requests = await fixture.evaluate(`${stateRequests}.map(({ startTime, responseEnd }) => ({ startTime, responseEnd }))`);
  assert.equal(requests.length, 13);
  for (let i = 2; i < requests.length; i++) assert.ok(requests[i].startTime >= requests[i - 1].responseEnd);

  // Inject a wrong marker after a real HTTP response to check failure without another server.
  await fixture.evaluate(`{
    const fetchState = window.fetch;
    window.fetch = async (...args) => {
      const response = await fetchState(...args);
      await response.json();
      return Response.json({ marker: 'REMOTE' });
    };
  }`);
  await fixture.click('#latency');
  await until(async () => await latencyText() === 'LOCAL: 0/12 verified · failed (marker mismatch)');
  assert.equal(await fixture.evaluate(`${stateRequests}.length`), 14);
  assert.equal(await fixture.evaluate('document.querySelector("#latency").disabled'), false);
});
