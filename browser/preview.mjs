import { realpath } from 'node:fs/promises';
import { PassThrough } from 'node:stream';
import { fileURLToPath } from 'node:url';
import { runLocalBrowser } from './local-browser.mjs';

async function openPreviewTabs({ send }) {
  const { targetInfos } = await send('Target.getTargets');
  const first = targetInfos.find(target => target.type === 'page');
  const fixture = number => `data:text/html;charset=utf-8,${encodeURIComponent(
    `<title>DDG Preview ${number}</title><label>한글 입력 <input></label>`,
  )}`;
  await send('Target.createTarget', { url: fixture(2), background: true });
  const { sessionId } = await send('Target.attachToTarget', { targetId: first.targetId, flatten: true });
  await send('Page.navigate', { url: fixture(1) }, sessionId);
}

// import.meta.main was added partway through Node 22.
if (import.meta.main ?? (process.argv[1] && await realpath(process.argv[1]).catch(() => null) === fileURLToPath(import.meta.url))) {
  const args = process.argv.slice(2);
  if (args.length && (args.length !== 2 || args[0] !== '--url' || !args[1] || args[1].startsWith('--'))) {
    throw new Error('Usage: node preview.mjs [--url http://localhost:PORT/path]');
  }
  const input = new PassThrough();
  const interrupt = () => input.end();
  process.on('SIGINT', interrupt);
  try {
    await runLocalBrowser(input, { url: args[1], afterLaunch: args.length ? undefined : openPreviewTabs });
  } finally {
    process.off('SIGINT', interrupt);
    input.destroy();
  }
}
