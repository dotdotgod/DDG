import { createHash } from 'node:crypto';

const MIME = new Map([['png', 'image/png'], ['jpeg', 'image/jpeg'], ['webp', 'image/webp']]);
const MiB = 1024 * 1024;
const WIDGET = 'ddg-pi-attach';
const approvalKeys = ['provenance', 'sha256', 'host_id', 'runner_id', 'runner_version'];
const sessionKeys = ['session_id', 'run_generation', 'pty_id'];
const targetKeys = [...sessionKeys, 'control_epoch', 'draft_id'];
const itemKeys = ['index', 'kind', 'byte_len', 'sha256', 'bytes'];
const same = (a, b, keys) => !!a && !!b && keys.every((k) => a[k] === b[k]);
const hex = (s) => typeof s === 'string' && s.length === 64 && !/[^0-9a-f]/u.test(s);
const exact = (s) => typeof s === 'string' && s.length > 0 && !/[\s\p{Cc}*?]/u.test(s);
const decimal = (s) => typeof s === 'string' && s.length > 0 && !/[^0-9]/u.test(s);
const prompt = (text) => typeof text === 'string' && !/^[!/]/u.test(text.trimStart());

// There is no production provisioner yet. Pi discovery alone grants no recipient capability.
export default function inactive() {}

// `endpoint` is an in-process capability from the approved host loader, not Pi input, env,
// an event bus topic, or data decoded from a request. See README for the transport contract.
export function register(pi, endpoint) {
  const approval = { ...endpoint.approval };
  const target = { ...endpoint.target };
  if (!hex(approval.sha256) || approval.runner_id !== 'pi' || !exact(approval.provenance)
      || !exact(approval.host_id) || !/^\d+\.\d+\.\d+$/u.test(approval.runner_version)
      || approval.runner_version.trim() !== approval.runner_version
      || !exact(target.session_id) || !decimal(target.run_generation) || !Number.isInteger(target.pty_id)) return;

  const batches = new Set();
  const requests = new Set();
  let live;
  let unbind;
  let queue = [];
  let queuedFor;
  const current = (expected) => {
    const state = endpoint.current();
    return state?.normal === true && same(expected, target, sessionKeys)
      && decimal(expected.control_epoch) && exact(expected.draft_id)
      && same(state.target, expected, targetKeys) && same(state.approval, approval, approvalKeys);
  };
  const clear = () => {
    queue = [];
    queuedFor = undefined;
    live?.ui.setWidget(WIDGET, undefined);
  };

  pi.on('session_start', (_event, ctx) => {
    if (ctx.mode !== 'tui' || !ctx.hasUI || live) return;
    live = ctx;
    unbind = endpoint.bind((request) => {
      if (live !== ctx || !current(request?.target) || !ctx.isIdle() || ctx.hasPendingMessages()
          || !prompt(ctx.ui.getEditorText()) || !same(request.approval, approval, approvalKeys)) return;
      const { staged_batch_id, client_request_id, items } = request;
      if (typeof staged_batch_id !== 'string' || staged_batch_id.length !== 36
          || !/^bat_[0-9a-f]{32}$/u.test(staged_batch_id) || batches.has(staged_batch_id)
          || !exact(client_request_id) || requests.has(client_request_id)
          || !Array.isArray(items) || items.length < 1 || items.length > 8) return;

      let size = 0;
      const images = [];
      for (const [index, item] of items.entries()) {
        // Bounded immutable bytes from the host's committed store. No path reads in Pi.
        if (!item || Object.keys(item).length !== itemKeys.length || !itemKeys.every((k) => Object.hasOwn(item, k))
            || item.index !== index || !MIME.has(item.kind) || !Buffer.isBuffer(item.bytes)
            || item.byte_len !== item.bytes.length || item.byte_len < 1 || item.byte_len > 20 * MiB
            || (size += item.byte_len) > 64 * MiB || !hex(item.sha256)
            || item.sha256 !== createHash('sha256').update(item.bytes).digest('hex')) return;
        images.push({ type: 'image', mimeType: MIME.get(item.kind), data: item.bytes.toString('base64') });
      }
      if (!current(request.target)) return;
      if (!same(queuedFor, request.target, targetKeys)) queue = [];
      queuedFor = { ...request.target };
      batches.add(staged_batch_id);
      requests.add(client_request_id);
      queue.push(...images);
      ctx.ui.setWidget(WIDGET, [`DDG: ${queue.length} image(s) queued for manual submit (${queue.map(i => i.mimeType.slice(6)).join(', ')})`]);
      return { session_id: target.session_id, run_generation: target.run_generation, pty_id: target.pty_id,
        staged_batch_id, client_request_id, expected_runner_id: approval.runner_id, confirmed_count: images.length };
    });
  });

  pi.on('input', (event) => {
    if (!live || !queue.length || event.source !== 'interactive' || !prompt(event.text)) return;
    if (!current(queuedFor)) { clear(); return; }
    if (event.streamingBehavior) return;
    const images = [...(event.images ?? []), ...queue];
    clear();
    return { action: 'transform', text: event.text, images };
  });
  pi.on('session_shutdown', () => {
    try { clear(); } finally {
      live = undefined;
      unbind?.();
      unbind = undefined;
    }
  });
}
