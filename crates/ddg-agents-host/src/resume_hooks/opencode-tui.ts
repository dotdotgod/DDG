// ddg-agent-resume v1 — OpenCode v2 local TUI entry (plugins/ddg-agent-resume/tui.ts).
import { execFile } from "node:child_process";
import { randomUUID } from "node:crypto";
import { realpathSync, statSync } from "node:fs";
import { isAbsolute } from "node:path";

const host = __DDG_HOST_PATH__;
const sessionID = /^ses_[a-f0-9]{12}[A-Za-z0-9]{14}$/;

export default {
    id: "ddg-agent-resume",
    setup(context) {
        if (!process.env.DDG_SESSION_TOKEN || !process.env.DDG_HOST_SOCK ||
            !process.stdin.isTTY || !process.stdout.isTTY) return;

        let bound;
        let pending;
        let retryAt = 0;
        const bridge = (args) => new Promise((resolve) => {
            execFile(host, ["session", ...args], { timeout: 1500, maxBuffer: 4096 }, (error) => resolve(!error));
        });
        const unbind = async () => {
            if (bound && !await bridge(["unbind-agent", "--invocation-nonce", bound.nonce])) return false;
            bound = undefined;
            return true;
        };
        function active() {
            // Service events can describe other clients; only consult the visible route.
            const route = context.ui.router.current();
            if (route.type !== "session") return;
            const id = route.sessionID;
            if (typeof id !== "string" || id.length !== 30 || !sessionID.test(id)) return;
            const session = context.data.session.get(id);
            const directory = session?.location?.directory;
            if (session?.id !== id || session.parentID || !directory || !isAbsolute(directory)) return;
            try {
                const cwd = realpathSync(directory);
                if (Buffer.byteLength(cwd) <= 4096 && !/[\x00-\x1f\x7f]/.test(cwd) && statSync(cwd).isDirectory()) {
                    return { id, cwd };
                }
            } catch { /* A missing local directory is not resumable. */ }
        }
        const sync = async () => {
            const target = active();
            if (bound?.id === target?.id && bound?.cwd === target?.cwd) return true;
            // One bridge command per tick: re-read the route after unbinding instead of binding a stale target.
            if (bound) return unbind();
            const { id, cwd } = target;
            const nonce = randomUUID();
            if (!await bridge(["bind-agent", "--provider", "opencode", "--conversation-id", id,
                "--cwd", cwd, "--launch-mode", "interactive_shell", "--invocation-nonce", nonce])) return false;
            bound = { id, cwd, nonce };
            return true;
        };
        function tick() {
            if (pending || performance.now() < retryAt) return;
            pending = sync().catch(() => false).then((ok) => {
                // In particular, the first bind may race DDG's resume commit.
                if (!ok) retryAt = performance.now() + 2000;
                pending = undefined;
            });
        }
        // The router exposes a getter, not a subscription.
        const timer = setInterval(tick, 250);
        timer.unref();
        tick();
        return async () => {
            clearInterval(timer);
            await pending;
            await unbind().catch(() => false);
        };
    },
};
