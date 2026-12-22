import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import { once } from 'node:events';
import { watch } from 'node:fs';
import { mkdtemp, readdir, realpath, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { setTimeout as delay } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';

const node = await realpath(process.execPath);
const peer = await realpath(fileURLToPath(new URL('./peer.mjs', import.meta.url)));
const open = {
  op: 'open', version: 1, appInstance: 'browser-한"1', hostId: 'local',
  parentId: 'ses_00000000000000000000000001', generation: 1, mode: 'agent',
};
const detach = { op: 'detach', version: 1, appInstance: open.appInstance };
const openAtMaxGeneration = JSON.stringify(open).replace('"generation":1', '"generation":18446744073709551615');

function lengthHeader(length) {
  const header = Buffer.alloc(4);
  header.writeUInt32BE(length);
  return header;
}

function frame(value) {
  const body = Buffer.from(typeof value === 'string' || Buffer.isBuffer(value) ? value : JSON.stringify(value));
  return Buffer.concat([lengthHeader(body.length), body]);
}

async function withPeer(exercise, args = []) {
  const scratch = await mkdtemp(join(await realpath(tmpdir()), 'ddg-peer-test-'));
  const changes = [];
  const watcher = watch(scratch, (_event, name) => {
    if (name?.startsWith('ddg-chrome-')) changes.push(name);
  });
  const child = spawn(node, [peer, ...args], {
    cwd: scratch,
    env: { PATH: '/usr/bin:/bin', HOME: scratch, TMPDIR: scratch },
    stdio: ['pipe', 'pipe', 'pipe'],
  });
  child.stdin.on('error', () => {}); // An early rejection can close the input pipe.
  const stdout = [];
  const stderr = [];
  child.stdout.on('data', chunk => stdout.push(chunk));
  child.stderr.on('data', chunk => stderr.push(chunk));
  const closed = once(child, 'close');
  closed.catch(() => {});
  // Close stdin first if the test stalls, so the peer can still clean up Chrome.
  const timeout = setTimeout(() => child.stdin.end(), 25_000);
  const kill = setTimeout(() => child.kill('SIGKILL'), 35_000);
  try {
    await exercise({ child, scratch, changes, stdout, stderr, closed });
    await closed;
  } finally {
    child.stdin.end();
    await closed.catch(() => {});
    clearTimeout(timeout);
    clearTimeout(kill);
    watcher.close();
    await rm(scratch, { recursive: true, force: true });
  }
}

function assertRejected(stdout, stderr) {
  assert.deepEqual(Buffer.concat(stdout), Buffer.alloc(0));
  assert.equal(Buffer.concat(stderr).toString(), 'Browser peer failed.\n');
}

for (const [name, input, args] of [
  ['extra argv', frame(open), ['unexpected']],
  ['empty frame', lengthHeader(0)],
  ['oversized frame', lengthHeader(4097)],
  ['partial header', Buffer.from([0, 0, 0])],
  ['partial body', frame(open).subarray(0, -1)],
  ['invalid UTF-8', frame(Buffer.from([0xff]))],
  ['invalid JSON', frame('{')],
  ['positional command', frame(['open', 1, open.appInstance])],
  ['unsupported version', frame({ ...open, version: 2 })],
  ['non-integer version token', frame(JSON.stringify(open).replace('"version":1', '"version":1.0'))],
  ['duplicate version', frame(JSON.stringify(open).replace('"version":1', '"version":1,"vers\\u0069on":1'))],
  ['user mode', frame({ ...open, mode: 'user' })],
  ['unknown field', frame({ ...open, url: 'secret-do-not-log' })],
  ['missing field', frame({ ...open, hostId: undefined })],
  ['invalid instance', frame({ ...open, appInstance: ' ' })],
  ['invalid parent', frame({ ...open, parentId: 'not-a-session' })],
  ['zero generation', frame({ ...open, generation: 0 })],
  ['overflow generation', frame(openAtMaxGeneration.replace('18446744073709551615', '18446744073709551616'))],
  ['unexpected first op', frame(detach)],
]) {
  test(`rejects ${name} without starting Chrome`, async () => {
    await withPeer(async ({ child, scratch, changes, stdout, stderr, closed }) => {
      // Truncated frames need EOF to be distinguishable from fragmented input.
      if (name.startsWith('partial')) child.stdin.end(input);
      else child.stdin.write(input);
      assert.deepEqual(await closed, [1, null]);
      assertRejected(stdout, stderr);
      assert.deepEqual(await readdir(scratch), []);
      assert.deepEqual(changes, []); // Even transient profile creation would be visible.
    }, args);
  });
}

function browserPids(profile) {
  return execFileSync('/bin/ps', ['-ax', '-o', 'pid=,command='], { encoding: 'utf8' })
    .split('\n')
    .filter(line => line.includes(`--user-data-dir=${profile}`))
    .map(line => Number(line.trim().split(/\s+/, 1)[0]));
}

async function assertBrowserStopped(profile) {
  // Chrome helpers can outlive the reaped browser process by a short interval.
  const deadline = performance.now() + 5_000;
  while (browserPids(profile).length && performance.now() < deadline) await delay(50);
  assert.deepEqual(browserPids(profile), []);
}

async function ready(child, stdout, scratch, closed) {
  const input = frame(openAtMaxGeneration);
  const split = input.indexOf(Buffer.from('한')) + 1;
  child.stdin.write(input.subarray(0, 2));
  await new Promise(resolve => child.stdin.write(input.subarray(2, split), resolve));
  child.stdin.write(input.subarray(split));
  const expected = frame(detach);
  while (Buffer.concat(stdout).length < expected.length) {
    await Promise.race([once(child.stdout, 'data'), closed.then(result => {
      assert.fail(`peer exited before Detach: ${result}`);
    })]);
  }
  assert.deepEqual(Buffer.concat(stdout), expected);
  const profiles = await readdir(scratch);
  assert.equal(profiles.length, 1);
  assert.match(profiles[0], /^ddg-chrome-/);
  const profile = join(scratch, profiles[0]);
  assert.ok(!(await readdir(profile)).includes('DevToolsActivePort'));
  assert.ok(browserPids(profile).length > 0, 'real Chrome is running on the isolated profile');
  return profile;
}

for (const [name, reply, clean] of [
  ['echo then revocation EOF', detach, true],
  ['revocation EOF before echo', null, true],
  ['foreign instance echo', { ...detach, appInstance: 'different' }, false],
  ['wrong op echo', { ...detach, op: 'attach' }, false],
  ['coalesced echo and unsolicited frame', Buffer.concat([frame(detach), frame(detach)]), false],
]) {
  test(`real headless Chrome: ${name}, then process and profile cleanup`, { timeout: 40_000 }, async () => {
    await withPeer(async ({ child, scratch, stdout, stderr, closed }) => {
      const profile = await ready(child, stdout, scratch, closed);
      if (reply) child.stdin.write(Buffer.isBuffer(reply) ? reply : frame(reply));
      if (clean) {
        if (reply) {
          await delay(100);
          assert.equal(child.exitCode, null);
          assert.ok(browserPids(profile).length > 0, 'echo did not close Chrome');
        }
        child.stdin.end();
      }
      assert.deepEqual(await closed, [clean ? 0 : 1, null]);
      assert.equal(Buffer.concat(stderr).toString(), clean ? '' : 'Browser peer failed.\n');
      assert.deepEqual(Buffer.concat(stdout), frame(detach));
      assert.deepEqual(await readdir(scratch), []);
      await assertBrowserStopped(profile);
    });
  });
}

test('revocation during startup exits cleanly without announcing readiness', { timeout: 40_000 }, async () => {
  await withPeer(async ({ child, scratch, stdout, stderr, closed }) => {
    child.stdin.end(frame(open));
    assert.deepEqual(await closed, [0, null]);
    assert.deepEqual(Buffer.concat(stdout), Buffer.alloc(0));
    assert.deepEqual(Buffer.concat(stderr), Buffer.alloc(0));
    assert.deepEqual(await readdir(scratch), []);
  });
});
