// Internal entry point: Core verifies the Node/peer paths, clears the environment,
// and supplies private pipes and scratch space. The wire format is not authentication.
import { launchChrome } from './runtime.mjs';

const MAX_FRAME = 4096;
const utf8 = new TextDecoder('utf-8', { fatal: true, ignoreBOM: true });
const invalid = () => new Error('invalid browser command');

async function* frames(stream) {
  const buffer = Buffer.alloc(4 + MAX_FRAME);
  let used = 0;
  let end = 4;
  for await (const chunk of stream) {
    let offset = 0;
    while (offset < chunk.length) {
      const size = Math.min(end - used, chunk.length - offset);
      chunk.copy(buffer, used, offset, offset + size);
      offset += size;
      used += size;
      if (used !== end) continue;
      if (end === 4) {
        const length = buffer.readUInt32BE(0);
        if (length === 0 || length > MAX_FRAME) throw invalid();
        end += length;
      } else {
        const json = utf8.decode(buffer.subarray(4, end));
        used = 0;
        end = 4;
        yield json;
      }
    }
  }
  if (used !== 0) throw invalid();
}

function command(json, fields) {
  const value = JSON.parse(json, (key, item, { source } = {}) => {
    if (key === 'version' && source !== '1') throw invalid();
    // Check the raw lexeme: the wire generation is NonZeroU64, not a JS Number.
    if (key === 'generation' && (typeof item !== 'number' ||
        !/^[1-9][0-9]{0,19}$/.test(source) || BigInt(source) > 0xffff_ffff_ffff_ffffn)) {
      throw invalid();
    }
    return item;
  });
  // JSON.parse drops duplicate keys; count key tokens before matching the exact shape.
  const keys = [...json.matchAll(/"(?:[^"\\]|\\.)*"([ \t\r\n]*:)?/g)].filter(match => match[1]);
  if (!value || typeof value !== 'object' || Array.isArray(value) ||
      keys.length !== fields.length || Object.keys(value).length !== fields.length ||
      !fields.every(field => Object.hasOwn(value, field))) throw invalid();
  return value;
}

function opaqueId(value) {
  return typeof value === 'string' && value.length > 0 &&
    !/^\p{White_Space}|\p{White_Space}$|[\p{Cc}\p{Cs}]/u.test(value);
}

function writeFrame(value) {
  const body = Buffer.from(JSON.stringify(value));
  const header = Buffer.alloc(4);
  header.writeUInt32BE(body.length);
  return new Promise((resolve, reject) => {
    process.stdout.write(Buffer.concat([header, body]), error => error ? reject(error) : resolve());
  });
}

async function checkBlankPage(chrome) {
  const version = await chrome.send('Browser.getVersion');
  if (!version.product?.includes('Chrome/') || !version.userAgent?.includes('HeadlessChrome/') ||
      !version.protocolVersion) {
    throw new Error('not headless Chrome');
  }
  const { targetInfos } = await chrome.send('Target.getTargets');
  const page = targetInfos.find(target => target.type === 'page' && target.url === 'about:blank');
  if (!page) throw new Error('no blank page');
  const { sessionId } = await chrome.send('Target.attachToTarget', { targetId: page.targetId, flatten: true });
  const { frameTree } = await chrome.send('Page.getFrameTree', {}, sessionId);
  if (frameTree.frame.url !== 'about:blank') throw new Error('not a blank page');
}

async function run() {
  if (process.argv.length !== 2) throw invalid();
  const input = frames(process.stdin);
  let launch;
  try {
    const open = await input.next();
    if (open.done) return;
    const { op, mode, appInstance, hostId, parentId } = command(open.value,
      ['op', 'version', 'mode', 'appInstance', 'hostId', 'parentId', 'generation']);
    if (op !== 'open' || mode !== 'agent' || !opaqueId(appInstance) || !opaqueId(hostId) ||
        typeof parentId !== 'string' || !/^ses_[0-7][0-9abcdefghjkmnpqrstvwxyz]{25}$/.test(parentId)) {
      throw invalid();
    }

    // A trusted host is silent during startup, but may revoke by closing stdin.
    const incoming = input.next();
    launch = launchChrome();
    const ready = launch.then(async chrome => {
      await checkBlankPage(chrome);
      return chrome;
    });
    const started = await Promise.race([incoming.then(frame => {
      if (!frame.done) throw invalid();
    }), ready]);
    if (!started) return;

    const lostChrome = started.disconnected.then(() => { throw new Error('Chrome disconnected'); });
    await Promise.race([lostChrome, (async () => {
      await writeFrame({ op: 'detach', version: 1, appInstance });
      const echo = await incoming;
      if (echo.done) return; // Revocation can beat the echo.
      const reply = command(echo.value, ['op', 'version', 'appInstance']);
      if (reply.op !== 'detach' || reply.appInstance !== appInstance) throw invalid();
      if (!(await input.next()).done) throw invalid();
    })()]);
  } finally {
    process.stdin.destroy();
    // If EOF won during startup, still take ownership of and close the browser.
    const chrome = await launch?.catch(() => {});
    await chrome?.close();
  }
}

// A broken output pipe is handled by the write callback. Never log raw errors,
// since JSON/parser and CDP errors can include identifiers, paths or payloads.
process.stdout.on('error', () => {});
try {
  await run();
} catch {
  process.exitCode = 1;
  process.stderr.write('Browser peer failed.\n');
}
