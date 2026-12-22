import { createHash } from 'node:crypto';
import { Worker } from 'node:worker_threads';
import { once } from 'node:events';

const MAX_MODULE = 128 * 1024;
const MAX_IO = 64 * 1024;
const DEADLINE_MS = 5_000;
const SERVICE_ID = /^svc_[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/;

function snapshot(bytes, limit) {
  if (!(bytes instanceof Uint8Array) || !(bytes.buffer instanceof ArrayBuffer) || bytes.byteLength > limit) {
    throw new Error('Invalid or oversized managed Wasm bytes');
  }
  return new Uint8Array(bytes);
}

async function exchange(socket, request, signal) {
  const response = Buffer.alloc(MAX_IO);
  let length = 0;
  socket.end(request);
  for await (const chunk of socket) {
    signal.throwIfAborted();
    if (chunk.length > MAX_IO - length) throw new Error('Managed Wasm response exceeds limit');
    response.set(chunk, length);
    length += chunk.length;
  }
  return new Uint8Array(response.subarray(0, length));
}

async function transform(worker, signal, response) {
  const message = once(worker, 'message', { signal });
  if (response !== undefined) worker.postMessage(response, [response.buffer]);
  const [{ output, error }] = await message;
  if (error) throw new Error(error);
  return snapshot(output, MAX_IO);
}

/**
 * Trusted launcher only. verifyApproval authenticates the envelope against the
 * current Core context and exact service ID, and must return true to authorize.
 * The launcher owns the scoped SDK and aborts signal on revocation/parent exit.
 * ABI: request then response transforms on one instance; TCP response ends at EOF.
 */
export async function runManagedWasm({ bytes, input, approval, context, verifyApproval, sdk, serviceId, signal }) {
  if (!(signal instanceof AbortSignal) || typeof verifyApproval !== 'function' || !approval || !context ||
      typeof serviceId !== 'string' || !SERVICE_ID.test(serviceId)) throw new Error('Invalid managed Wasm launch');
  signal.throwIfAborted();
  const moduleBytes = snapshot(bytes, MAX_MODULE);
  const requestBytes = snapshot(input, MAX_IO);
  const { packageId, instanceId, parentSessionId, generation } = context;
  const digest = createHash('sha256').update(moduleBytes).digest('hex');
  const scope = Object.freeze({ digest, packageId, instanceId, parentSessionId, generation, serviceId });
  if (![packageId, instanceId, parentSessionId].every(value => typeof value === 'string' && value.length > 0) ||
      !Number.isSafeInteger(generation) || generation < 1 ||
      ['digest', 'packageId', 'instanceId', 'parentSessionId', 'generation'].some(key => approval[key] !== scope[key])) {
    throw new Error('Managed Wasm approval does not match the module or parent run');
  }
  const stop = new AbortController();
  const timer = setTimeout(() => stop.abort(new Error('Managed Wasm deadline exceeded')), DEADLINE_MS);
  let worker, socket;
  const revoke = () => stop.abort(new Error('Managed Wasm approval revoked'));
  signal.addEventListener('abort', revoke, { once: true });
  let cancel;
  const aborted = new Promise((_, reject) => {
    cancel = () => { socket?.destroy(); reject(stop.signal.reason); };
    stop.signal.addEventListener('abort', cancel, { once: true });
  });
  try {
    return await Promise.race([aborted, (async () => {
      if (await verifyApproval(approval, scope, stop.signal) !== true) throw new Error('Managed Wasm approval denied');
      stop.signal.throwIfAborted();
      if (!sdk.list().some(service => service.serviceId === serviceId && service.protocol === 'tcp')) {
        throw new Error('Managed Wasm service not approved');
      }
      worker = new Worker(new URL('./managed-worker.mjs', import.meta.url), {
        env: {}, execArgv: [],
        resourceLimits: { maxOldGenerationSizeMb: 32, maxYoungGenerationSizeMb: 8, stackSizeMb: 2 },
        workerData: { bytes: moduleBytes, input: requestBytes, limit: MAX_IO },
        transferList: [moduleBytes.buffer, requestBytes.buffer],
      });
      worker.on('error', error => stop.abort(error));
      worker.on('exit', () => stop.abort(new Error('Managed Wasm worker exited')));
      const request = await transform(worker, stop.signal);
      stop.signal.throwIfAborted();
      socket = await sdk.connect({ serviceId });
      // The SDK has no cancellation parameter; discard a connection arriving after revocation.
      if (stop.signal.aborted) {
        socket.destroy();
        stop.signal.throwIfAborted();
      }
      const response = await exchange(socket, request, stop.signal);
      socket.destroy();
      const result = await transform(worker, stop.signal, response);
      stop.signal.throwIfAborted();
      return result;
    })()]);
  } finally {
    clearTimeout(timer);
    signal.removeEventListener('abort', revoke);
    stop.signal.removeEventListener('abort', cancel);
    socket?.destroy();
    await worker?.terminate();
  }
}
