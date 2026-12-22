import { parentPort, workerData } from 'node:worker_threads';

// ABI v1: a single bounded memory, no imports or tables. Each transform edits
// bytes at offset zero and returns its output length (i32).
const MAX_PAGES = 4;

function checkLayout(bytes) {
  if (bytes.length < 8 || ![0, 97, 115, 109, 1, 0, 0, 0].every((b, i) => bytes[i] === b)) {
    throw new Error('Invalid Wasm header');
  }
  let offset = 8;
  let memory = false;
  function uint(end) {
    let n = 0;
    for (let i = 0; i < 5 && offset < end; i++) {
      const b = bytes[offset++];
      n += (b & 127) * 2 ** (7 * i);
      if (b < 128 && n <= 0xffffffff) return n;
    }
    throw new Error('Invalid Wasm integer');
  }
  while (offset < bytes.length) {
    const id = bytes[offset++];
    const size = uint(bytes.length);
    const end = offset + size;
    if (end > bytes.length) throw new Error('Truncated Wasm section');
    if (id === 2 && uint(end) !== 0) throw new Error('Wasm imports are not allowed');
    if (id === 4 && uint(end) !== 0) throw new Error('Wasm tables are not allowed');
    if (id === 5) {
      if (memory || uint(end) !== 1 || uint(end) !== 1) {
        throw new Error('Wasm requires one non-shared memory with an explicit maximum');
      }
      const min = uint(end);
      const max = uint(end);
      if (min > max || max > MAX_PAGES || offset !== end) throw new Error('Wasm memory exceeds limits');
      memory = true;
    }
    offset = end;
  }
  if (!memory) throw new Error('Missing Wasm memory');
}

function transform(memory, fn, input, limit) {
  if (input.length > memory.buffer.byteLength) throw new Error('Wasm input does not fit in memory');
  new Uint8Array(memory.buffer).set(input);
  const length = fn(input.length);
  if (!Number.isInteger(length) || length < 0 || length > limit || length > memory.buffer.byteLength) {
    throw new Error('Invalid Wasm output length');
  }
  return new Uint8Array(memory.buffer, 0, length).slice();
}

try {
  const { bytes, input, limit } = workerData;
  checkLayout(bytes);
  const module = new WebAssembly.Module(bytes);
  if (WebAssembly.Module.imports(module).length) throw new Error('Wasm imports are not allowed');
  const { memory, request, response } = new WebAssembly.Instance(module).exports;
  if (!(memory instanceof WebAssembly.Memory) || typeof request !== 'function' || typeof response !== 'function') {
    throw new Error('Missing Wasm transform exports');
  }
  const output = transform(memory, request, input, limit);
  parentPort.postMessage({ output }, [output.buffer]);
  parentPort.once('message', input => {
    try {
      const output = transform(memory, response, input, limit);
      parentPort.postMessage({ output }, [output.buffer]);
    } catch (error) {
      parentPort.postMessage({ error: error.message });
    }
  });
} catch (error) {
  parentPort.postMessage({ error: error.message });
}
