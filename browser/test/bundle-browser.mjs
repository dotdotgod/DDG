import { constants } from 'node:fs';
import { access, copyFile, lstat, mkdir, realpath, rm } from 'node:fs/promises';
import { isAbsolute, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

// Keep in sync with the trusted entry and its relative imports in service_bridge.rs.
const modules = [
  'service-browser.mjs', 'local-browser.mjs', 'policy.mjs', 'proxy.mjs', 'runtime.mjs', 'service-sdk.mjs',
  'embedded.mjs', 'host-browser.mjs',
];

async function stage(parent) {
  if (!parent || !isAbsolute(parent) || await realpath(parent) !== resolve(parent)) {
    throw new Error('Expected an absolute trusted output directory without symlink aliases');
  }
  const source = await realpath(fileURLToPath(new URL('../', import.meta.url)));
  const node = await realpath(process.execPath);
  const inputs = [...modules.map(name => [join(source, name), name]), [node, 'node']];
  for (const [path] of inputs) {
    if (await realpath(path) !== path || !(await lstat(path)).isFile()) {
      throw new Error(`file must be a regular file at its trusted path: ${path}`);
    }
  }
  const root = join(parent, 'ddg-plugin-browser');
  // Exclusive directory creation refuses even an existing empty directory or dangling symlink.
  await mkdir(root, { mode: 0o755 });
  try {
    if (await realpath(root) !== root) throw new Error('Invalid bundle directory');
    for (const [path, name] of inputs) {
      const file = join(root, name);
      await copyFile(path, file, constants.COPYFILE_EXCL);
      if (await realpath(file) !== file || !(await lstat(file)).isFile()) {
        throw new Error('Invalid staged browser file');
      }
    }
    await access(join(root, 'node'), constants.X_OK);
  } catch (error) {
    await rm(root, { recursive: true, force: true });
    throw error;
  }
  return root;
}

try {
  if (process.argv.length !== 3) throw new Error('Usage: node test/bundle-browser.mjs <absolute trusted output parent>');
  console.log(await stage(process.argv[2]));
} catch (error) {
  console.error(error.message);
  process.exitCode = 1;
}
