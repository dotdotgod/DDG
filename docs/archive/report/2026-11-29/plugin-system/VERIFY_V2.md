# Plugin system `V2/S2` live macOS GPUI window verification report

[Report index](README.md) · [Implementation batch report](BATCH_I1_I10.md) · [V3/S3 remote SSH verification report](VERIFY_V3.md) · [Active plan](../../../../plan/plugin-system/README.md)

- **Date:** 2026-11-29
- **Environment:** Live macOS arm64 GPUI window (`./target/debug/ddg-agents-native`, isolated stack `/tmp/ddg-v2-s2`, existing `~/.config/ddg/` unaffected)
- **Verification method:** Real key input via `CGEvent`, visual inspection of Retina window captures from `screencapture -l <wid>`, and cross-checks of `ddg session ls/read`, `plugin ls/call`, and PIDs on the isolated host
- **Verdict:** **`V2/S2` PASS (all 5 checks plus survival across `⌘Q` and reconnection)** · Cleanup complete (isolated PIDs remaining: `0`; `/tmp/ddg-v2-s2` removed)

---

## 1. Live verification results by check

| Check | Action | Visual and host-side findings | Verdict |
|---|---|---|---|
| **1. Declarative badge and identification without relying on color** | Displayed the `s2_demo` `check` + `S2-OK` badge on the first tab in `S2-Main` (state: `Blocked`) | Both the top tab bar (`1 >_ sh ! check S2-OK x`) and the sidebar's `Agents > Needs Attention` (`>_ S2-Main 1h ! check S2-OK`) showed the icon and label side by side without obscuring the default `!` badge. Confirmed that `Reload` replaced the generation (`gen 1 → 2`) and automatically removed the old generation's badge. | **PASS** |
| **2. Shortcut protection and palette (`⌘⇧K`)** | Pressed `⌘⇧P`, `⌘T`/`⌘W`, and `⌘⇧K` | `⌘⇧P` opened the existing `Launch Agent` modal, including `Plugin Commands...`. `⌘T` created a default new tab (`sessions 2 → 3`), and `⌘W` closed it (`3 → 2`). `⌘⇧K` (`postToPid`) opened the **Plugin Commands** palette. `S2 Conflict Cmd+T` and `S2 Conflict Cmd+Shift+P` displayed **`[충돌·팔레트]`** (“conflict · palette”), and `↑↓`/`Enter` selected and ran commands as expected. *(At the global HID tap level, macOS or another app may intercept `⌘⇧K`, but `⌘⇧K` works when delivered to the app.)* | **PASS** |
| **3. Overlay TUI, environment isolation, `Esc` vs `Shift+Esc`, promotion, and `⌘⇧W`** | Pressed `⌘⇧G` → `Take Control` → `Esc` → `Shift+Esc` → reattached with `⌘⇧G` → `Open as Tab` → `⌘⇧W` in a new overlay → `Enter` | ① `⌘⇧G` opened the overlay for `ses_01m8ked6ca1v7ccdv5t7x6ywb1` (PID `18708`); the screen showed `Leaked bridge/session env count: 0 ([])`. ② After `Take Control`, `Esc` left the overlay open and the TUI printed `[ESC RECEIVED BY TUI]` (confirmed with `session read`). ③ `Shift+Esc` detached and restored focus without terminating `PID 18708`. Pressing `⌘⇧G` again reattached to the same `PID 18708` without creating a duplicate. ④ `Open as Tab` promoted the session from `Background` to tab `2` in the visible room `S2-Main`. ⑤ In the second overlay (`ses_01m8kefazw0z01neden41myxqa`, PID `19930`), `⌘⇧W` showed the inline confirmation bar `Terminate this TUI process? Cancel (Esc) Terminate (Enter)`. Pressing `Enter` immediately terminated and reaped `PID 19930` (`alive=NO`). | **PASS** |
| **4. Dedicated tab TUI and survival after `⌘Q`** | Ran `S2 Dedicated Tab TUI` from the palette → quit with `⌘Q` → relaunched the isolated `ddg-agents-native` | `ses_01m8keh2v30fm2300p4z0773yf` (PID `20994`, `Leaked bridge/session env count: 0 ([])`) was created as tab `3` in `S2-Main`. After the app quit normally with `⌘Q` (`exit 0`), both the promoted tab (`PID 18708`) and dedicated tab (`PID 20994`) remained `running` on the host. Relaunch (`PID 21318`) restored tabs `1·2·3` and their badges unchanged. | **PASS** |
| **5. `Settings > Plugins` · `Reload` / `Revoke`** | `⌘,` → `Plugins` tab → `Reload` → `Revoke` → confirmed `Revoke trust?` | The app displayed `s2_demo v0.1.0 · Running` (`link:/private/tmp/ddg-v2-s2/dev-s2`, `Capabilities: HostRead, UiBadge · Methods: 2 · Actions: 5`). Clicking `Reload` advanced the `ext.s2_demo.ping` generation (`gen: 1 → 2`) and displayed `Plugin settings updated`. Clicking `Revoke` showed a second confirmation (`Revoke trust? Cancel Revoke`). Confirming switched the display to `s2_demo v0.1.0 · Revoked` (`Methods: 0`, with a `Copy CLI command` prompt); `plugin ls` confirmed `status: "revoked"`. | **PASS** |

---

## 2. Cleanup and checks not run

- **Cleanup complete:** Quit the relaunched window (`PID 21318`) with `⌘Q`, stopped the isolated `host`/`core`/`holder` and all test PTYs, and deleted `/tmp/ddg-v2-s2` (`stray_v2_s2_procs=0`, `v2_s2_dir_exists=NO`).
- **External checks still `NOT RUN`:**
  - Public GitHub Release over the live network: `ddg plugin install <owner>/<repo>@<tag>` (verified only against the local HTTP fixture `UT-07`)
  - Live Windows (`ConPTY` / DACL) and mobile tests ([docs/plan/mobile-client/TESTS.md](../../../../plan/mobile-client/TESTS.md))
  - Remote `git push` and release publication
