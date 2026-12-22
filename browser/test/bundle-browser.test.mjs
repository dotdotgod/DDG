import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { mkdtemp, readdir, realpath, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';

const exec = promisify(execFile);

test('staged Browser bundle contains the Host worker without any extra runtime modules', async () => {
  const root = await realpath(await mkdtemp(join(tmpdir(), 'ddg-browser-bundle-')));
  try {
    const script = fileURLToPath(new URL('./bundle-browser.mjs', import.meta.url));
    const { stdout } = await exec(process.execPath, [script, root]);
    const bundle = join(root, 'ddg-plugin-browser');
    assert.equal(stdout.trim(), bundle);
    assert.deepEqual((await readdir(bundle)).sort(), [
      'embedded.mjs', 'host-browser.mjs', 'local-browser.mjs', 'node', 'policy.mjs',
      'proxy.mjs', 'runtime.mjs', 'service-browser.mjs', 'service-sdk.mjs',
    ]);
    // Bad arguments exercise module loading without needing a Chrome process.
    await assert.rejects(exec(join(bundle, 'node'), [join(bundle, 'host-browser.mjs')]), {
      code: 1, stdout: '{"error":"unavailable"}\n', stderr: '',
    });
  } finally { await rm(root, { recursive: true, force: true }); }
});
