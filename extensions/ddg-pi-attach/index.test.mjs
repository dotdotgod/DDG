import test from 'node:test';
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import inactive, { register } from './index.js';

test('ordinary Pi discovery has no recipient capability', () => {
  inactive({ on: () => assert.fail('registered without a provisioned endpoint') });
});

// Mock Pi and a private, host-provisioned endpoint. Neither a real Pi TUI nor a wire transport.
function fixture() {
  const handlers = new Map();
  const pi = { on: (name, fn) => handlers.set(name, fn) };
  let draft = 'existing draft';
  const widgets = [];
  const ctx = { mode: 'tui', hasUI: true, isIdle: () => true, hasPendingMessages: () => false,
    ui: { getEditorText: () => draft, setWidget: (_, value) => widgets.push(value) } };
  const approval = { provenance: 'pinned-release', sha256: '1'.repeat(64), host_id: 'host1', runner_id: 'pi', runner_version: '1.8.0' };
  const target = { session_id: 'ses_one', run_generation: '1', pty_id: 17, control_epoch: '3', draft_id: 'draft1' };
  let current = { approval, target, normal: true };
  let receive;
  const bind = (fn) => { receive = fn; return () => { receive = undefined; }; };
  const png = Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAACklEQVQIHWP4DwABAQEAG7buVgAAAABJRU5ErkJggg==', 'base64');
  const item = { index: 0, kind: 'png', byte_len: png.length, sha256: createHash('sha256').update(png).digest('hex'), bytes: png };
  const request = { target, approval, staged_batch_id: 'bat_' + 'a'.repeat(32), client_request_id: 'request1', items: [item] };
  register(pi, { approval, target, current: () => current, bind });
  handlers.get('session_start')({}, ctx);
  return { handlers, ctx, widgets, request, deliver: (req = request) => receive?.(req),
    setDraft: (v) => { draft = v; }, setCurrent: (v) => { current = v; } };
}

test('receipt queues ImageContent before ACK, keeps the existing draft, and only interactive input consumes it', () => {
  const f = fixture();
  assert.deepEqual(f.deliver(), { session_id: 'ses_one', run_generation: '1', pty_id: 17,
    staged_batch_id: f.request.staged_batch_id, client_request_id: 'request1', expected_runner_id: 'pi', confirmed_count: 1 });
  assert.equal(f.ctx.ui.getEditorText(), 'existing draft');
  assert.match(f.widgets.at(-1)[0], /1 image/);
  const input = f.handlers.get('input');
  for (const source of ['rpc', 'extension']) assert.equal(input({ source, text: 'not human' }, f.ctx), undefined);
  f.setDraft('existing draft + explanation');
  const event = { source: 'interactive', text: f.ctx.ui.getEditorText(), images: [] };
  assert.deepEqual(input(event, f.ctx), { action: 'transform', text: event.text,
    images: [{ type: 'image', mimeType: 'image/png', data: f.request.items[0].bytes.toString('base64') }] });
  assert.equal(input(event, f.ctx), undefined);
  assert.equal(f.deliver(), undefined); // even after submission
  assert.equal(f.deliver({ ...f.request, staged_batch_id: 'bat_' + 'b'.repeat(32) }), undefined);
});

test('malformed batch, changed target/approval, paths, shell and shutdown cannot register', () => {
  const f = fixture();
  const req = f.request;
  for (const change of [
    { target: { ...req.target, control_epoch: '4' } },
    { approval: { ...req.approval, runner_version: '*' } },
    { items: [{ ...req.items[0], path: '/etc/passwd' }] },
    { items: [{ ...req.items[0], sha256: 'a'.repeat(64) }] },
    { items: [{ ...req.items[0], kind: 'pdf' }] },
  ]) assert.equal(f.deliver({ ...req, ...change }), undefined);
  f.setDraft(' !echo danger');
  assert.equal(f.deliver(), undefined);
  f.setDraft('normal');
  f.setCurrent({ approval: req.approval, target: req.target, normal: false });
  assert.equal(f.deliver(), undefined);
  f.handlers.get('session_shutdown')();
  assert.equal(f.deliver(), undefined);
  assert.equal(f.widgets.length, 1); // shutdown clears the widget; nothing was queued
});

test('malformed second item does not queue the first; revoked targets cannot submit queued images', () => {
  const f = fixture();
  const req = f.request;
  assert.equal(f.deliver({ ...req, items: [...req.items, req.items[0]] }), undefined);
  assert.deepEqual(f.widgets, []);
  assert.equal(f.deliver().confirmed_count, 1);
  f.setCurrent({ approval: req.approval, target: { ...req.target, draft_id: 'new-draft' }, normal: true });
  assert.equal(f.handlers.get('input')({ source: 'interactive', text: 'other draft' }), undefined);
  assert.equal(f.widgets.at(-1), undefined);
  const target = { ...req.target, draft_id: 'new-draft' };
  assert.equal(f.deliver(), undefined);
  assert.equal(f.deliver({ ...req, target, staged_batch_id: 'bat_' + 'c'.repeat(32), client_request_id: 'request2' }).confirmed_count, 1);
});
