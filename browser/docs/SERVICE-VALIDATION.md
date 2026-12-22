# Service Browser validation

## Local Chromium regression

From the repository root with Node 22 and Chrome/Chromium already installed:

```sh
node --test service-isolation.test.mjs service-browser.test.mjs
```

The tests use real headless Chromium with loopback fixtures and stubbed DNS, not Cloud or Mesh. The isolation test keeps two browsers open at the same `http://127.0.0.1:P/` origin with distinct mock bridges and backends. It checks cookie and localStorage separation, SPA and direct `/settings` navigation, fetch/XHR, and fresh WebSocket updates and HTTP requests in B after A's bridge fails. It checks that the local twin receives zero HTTP or WS hits, neither live profile has `DevToolsActivePort`, and each profile directory is deleted on its own exit. The existing browser test covers reload, new tabs, HMR and request guards separately.

## Two-machine operator check (requires real Cloud Mesh; not run by local tests)

Use two machines you control and a test parent session on the remote machine. Use matching service-capable CLI and Host builds, a signed-in personal Cloud operator with access to the remote machine, and trusted copies of this checkout. On the client, use an interactive OS terminal **outside** DDG sessions/plugins and a supported graphical Chrome/Chromium installation. Do not remove session environment variables to bypass that restriction. Do not capture bridge bootstrap, proxy credentials, or `DDG_SESSION_TOKEN`.

1. Pick the same unused TCP port on both machines (e.g. `43127`). From the checkout in the **remote DDG parent session**, launch the fixture in the foreground so the listener stays owned by that run:

   ```sh
   node test/service-twin.mjs REMOTE 43127
   ```

   From the checkout in a separate client shell, run the local decoy:

   ```sh
   node test/service-twin.mjs LOCAL 43127
   ```

   Both should report `HTTP=0 WS=0 activeWS=0`. Do not browse or probe the local decoy directly during the check.

2. In the client operator TTY at the repository root, supply the remote Cloud machine ID, DDG parent session ID and current run generation as `MACHINE`, `PARENT`, `GENERATION`. List services and set `SERVICE_ID` to the listed TCP ID for `43127`:

   ```sh
   ddg service ls "cloud:$MACHINE" "$PARENT" "$GENERATION"
   ddg service browser "cloud:$MACHINE" "$PARENT" "$GENERATION" "$SERVICE_ID" \
     --node "$(command -v node)" --entry "$PWD/service-browser.mjs"
   ```

   First press Enter without `approve`: expect a decline, no browser and no service traffic. Repeat, checking the machine, parent, generation, Node/entry paths, service ID and port at the prompt before typing `approve`. Do not pipe the response or use `--json` for the browser command.

3. Expect `REMOTE`, `API: REMOTE` and an incrementing `HMR: REMOTE #…` counter. This fixture sends periodic WebSocket text updates, not real framework rebuilds. Click **SPA settings**, reload, and type `http://127.0.0.1:43127/settings` in the address bar. Open that same URL in a second tab in the service browser. Both tabs should show the remote marker, API and live updates, without a proxy sign-in dialog. The remote fixture should show HTTP and WS hits; the local fixture must show none.

4. In another tab in the same service browser, open `chrome://version` and record **Profile Path**. Its parent is the temporary `ddg-chrome-*` user-data directory (do not use your regular browser's path). While it exists, confirm there is no `DevToolsActivePort` in that directory. Close the version tab. With both fixture tabs live, press Ctrl-C in the operator TTY, then verify:
   - The CLI exits, the remote fixture's `activeWS` reaches zero, and the local twin still has zero hits.
   - The entire recorded `ddg-chrome-*` directory is gone without manual removal.
   - Reopening the same listed service requires a fresh `approve`; declining still opens nothing. `service ls` can still list the running service; a listed ID is not an approval. Socket closure and renewed consent are the observable checks; the CLI does not expose the host's internal lease table.

5. Approve a fresh launch, record its new profile path, and repeat the teardown checks by closing the **last service-browser window** instead of using Ctrl-C. The CLI should return on its own. Stop the two fixture processes with Ctrl-C and record their final counts (`LOCAL` must report `HTTP=0 WS=0 activeWS=0`). If the remote fixture is restarted during the check, list again and use the new service ID rather than reusing the old one.
