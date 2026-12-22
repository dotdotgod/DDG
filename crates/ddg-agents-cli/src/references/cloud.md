## DDG Cloud

- The Cloud API defaults to `https://agent-api.dotdotgod.com`; browser links use `https://agent.dotdotgod.com`. To use a custom origin for both, set `DDG_CLOUD_URL` or pass `--origin <url>` (takes precedence). Empty or invalid overrides are errors, not a request to use the default. Cloud commands never use `-H`.
- `ddg cloud login [--device]` uses browser sign-in, or a device code on headless Linux. `ddg cloud status` and `ddg cloud logout` affect only the operator session.
- `ddg cloud org ls` lists organizations. `ddg cloud machine ls [--org <slug>]` lists machines in the selected organization (Personal by default).
- `ddg cloud machine enroll [--org <slug>] [--name <label>]` registers the running local host only after browser confirmation. Check the organization and Host ID before approving. Use `ddg cloud machine status --sync` to reconcile an uncertain exchange. `ddg cloud machine unenroll` opens or prints the browser revocation link; it does not revoke or clear locally.
- Add `--no-open` to `cloud machine enroll` or `cloud machine unenroll` to get the confirmation URL without opening the browser, even on a desktop. Approval is still required in the browser.
- Native uses the same default and accepts `DDG_CLOUD_URL`. Neither client reads `cloud.json`. A default origin does not sign you in or register a host. Open **Settings → Machines** to sign in or retry Cloud discovery.
- With `--json`, interactive instructions and errors go to stderr; success writes one JSON object to stdout. Contact status reflects Cloud heartbeats, not tunnel reachability.

Registration enables remote access by default unless previously disabled. Check `ddg cloud access status` on the enrolled device. Only with explicit user permission, run `ddg cloud access enable` there to allow Cloud remote access. Use `ddg cloud access disable` to turn it off.

### Approve browser services for one run

Opening a Browser does not forward ports. In Native use **Services** with an eligible Cloud parent. Alternatively, from an operator shell outside sessions and plugins (no -H or --config):

- `ddg service ls cloud:<machine-id> <parent-session> <generation>` lists candidates. Verify the parent session ID, current run generation and ports.
- `ddg service browser cloud:<machine-id> <parent-session> <generation> <serviceId> [extraServiceId...] --node <absolute-path> --entry <absolute-service-browser.mjs>` requires trusted local files and interactive stdin and stderr, without --json. Review the machine, run, files and exact service list before typing approve. Access lasts until that browser closes.
