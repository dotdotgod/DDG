// ddg-agent-resume v1
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";
import { execFile } from "node:child_process";
import { randomUUID } from "node:crypto";
import { realpathSync, statSync } from "node:fs";
import { isAbsolute } from "node:path";

const host = __DDG_HOST_PATH__;
const uuid = /^[a-f0-9]{8}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{12}$/;
export default function (pi: ExtensionAPI) {
    let nonce: string | undefined;
    function bridge(args: string[]) {
        return new Promise<void>((resolve) => {
            if (!process.env.DDG_SESSION_TOKEN || !process.env.DDG_HOST_SOCK) return resolve();
            execFile(host, ["session", ...args], { timeout: 1500, maxBuffer: 4096 }, () => resolve());
        });
    }
    pi.on("session_start", async (_event, ctx) => {
        if (ctx.mode !== "tui" || !ctx.hasUI || !process.stdin.isTTY || !process.stdout.isTTY) return;
        try {
            const id = ctx.sessionManager.getSessionId();
            if (!uuid.test(id) || !ctx.sessionManager.getSessionFile() || !isAbsolute(ctx.cwd)) return;
            const cwd = realpathSync(ctx.cwd);
            if (Buffer.byteLength(cwd) > 4096 || /[\x00-\x1f\x7f]/.test(cwd) || !statSync(cwd).isDirectory()) return;
            nonce = randomUUID();
            await bridge(["bind-agent", "--provider", "pi", "--conversation-id", id, "--cwd", cwd,
                "--launch-mode", "interactive_shell", "--invocation-nonce", nonce]);
        } catch { /* Do not report provider paths or bridge errors. */ }
    });
    pi.on("session_shutdown", async () => {
        const old = nonce;
        nonce = undefined;
        if (old) await bridge(["unbind-agent", "--invocation-nonce", old]);
    });
}
