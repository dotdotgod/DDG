# ddg-mesh sidecar (v5)

Build from this directory with `GOTOOLCHAIN=go1.25.5 go build -o /private/scratch/ddg-mesh .`. The module pins `tailscale.com v1.94.1`. The sidecar is not an installer and does not call Cloud APIs or own Cloud credentials. Join/confirm, lease polling, route snapshot publication and host reload supervision are caller responsibilities.

ARM64 race verification: run `sh scripts/test-race-arm64.sh` from `mesh/`; it runs the full suite three times with the upstream gVisor race-only fix overlaid on a disposable dependency tree, without changing stock builds or module pins.

## Launch and IPC

- `operator-serve --run-dir <absolute-private-dir> --state-dir <absolute-private-dir> [--preview-port 18080]`
- `host-serve --run-dir <absolute-private-dir> --state-dir <absolute-private-dir> --organization-id <uuid> --machine-id <uuid> --mesh-node-id <uuid> --control-url <https-url> --hostname <name>`; write `{"authKey":"<single-use Headscale key or empty string>","stateKey":"<64 lowercase hex characters>"}` to a private stdin pipe as one LF-terminated JSON line (at most 64 KiB), then close the writer immediately. The sidecar requires EOF within five seconds. Do not pass keys in flags or environment variables.
- Private parent directories must already exist if creating a leaf; existing insecure leaves and state are rejected. Local IPC uses `mesh-host.sock` / `mesh-operator.sock`: private Unix sockets with peer UID checks or user-only Windows named pipes with peer SID checks (Core path naming). The host forwards port 41600 only to the fixed public `host.sock` in its run directory.
- One JSON object plus LF per connection: `{"method":"name","params":{}}`. Reply: `{"result":...}` or `{"error":"code"}`. Close to cancel a subscription or a forward. For raw `dial_host`, consume exactly one reply line, including LF, then use the remaining bytes as the DDG host stream; do not discard buffered bytes. Rust owns the final `expected_host_id` check before sending RPC frames.

Node state is stored in `tailscaled.state.enc` (AES-256-GCM, authenticated to the node scope). An existing `tailscaled.state` makes the node fail closed: the sidecar does not read, fall back to, or migrate plaintext state. Do not share node state directories between sidecar instances.

### Host

```json
{"method":"begin_lease","params":{}}
{"result":{"hostBootId":"b","requestStartedAtMonotonic":5199000,"activeStreams":0,"node":{"nodePublicKey":"nodekey:<64-hex>","meshIp":"100.64.0.1"}}}
{"method":"apply_lease","params":{"hostBootId":"b","credentialGeneration":1,"leaseSeq":7,"requestStartedAtMonotonic":5199000,"verdict":"Active","allowedOperatorKeys":[]}}
{"result":true}
{"error":"stale_context"}
```

Call `begin_lease` before each Cloud request and echo its **sidecar-relative nanoseconds** verbatim; never substitute wall clock or response time. The caller supplies nonzero generation and sequence, and verdict `Active`, `TransientError` or `DefinitiveRevoked`. `status {}` returns the same shape. The caller polls at the v5 cadence using `activeStreams`; `subscribe_lease_requests {}` emits `{"event":"lease_refresh","hostBootId":"b"}` after the initial acknowledgment for a stale idle first dial. Take the timestamp before initiating the corresponding Cloud check. Admission waits at most two seconds and requires a fresh `Active` verdict.

`TransientError` advances lease ordering but does not update the last confirmed request start or extend its deadline. It blocks new streams (including a first idle dial whose on-demand refresh failed). Already-admitted streams may continue only under the last confirmed lease in the same credential generation, until its original monotonic request start + 30 seconds, subject to the existing peer, route and local access checks. Without a valid prior lease there is nothing to retain. `DefinitiveRevoked` or a higher credential generation closes streams authorized by the old lease immediately. Lower generations and non-increasing sequences within a generation cannot restore access; a newer, unexpired `Active` verdict can restore admission.

`set_remote_access {hostBootId,enabled}` (initially off). `sync_routes {hostBootId,snapshotRevision,routes}` replaces the local allowlist; route fields are `exposureId,routeSlug,protocol,targetPort,enabled`. Targets are always `127.0.0.1`. A 41601 dial sends one JSON line `{exposureId,expectedMachineId,routeSlug,protocol}` and waits for `{"result":true}` before application bytes. Denial closes without bridging.

### Operator

```json
{"method":"status","params":{}}
{"result":{"daemonBootId":"b","epoch":0,"state":"inactive","hasActiveOrg":false}}
{"method":"switch_org","params":{"expectedDaemonBootId":"b","expectedEpoch":0,"cloudOrigin":"https://cloud.example","accountId":"00000000-0000-0000-0000-000000000001","organizationId":"00000000-0000-0000-0000-000000000002","orgKind":"personal"}}
{"result":{"daemonBootId":"b","epoch":1,"state":"active","hasActiveOrg":true}}
{"error":"stale_context"}
```

Every session method includes flat `daemonBootId,epoch,cloudOrigin,accountId,organizationId,operatorSessionId`. Use canonical lowercase UUIDs for Cloud IDs. Use HTTPS for Cloud origins except for HTTP on the literal loopback hosts `localhost`, `127.0.0.1`, and `[::1]`. Session methods add:

| Method | Additional params | Success |
|---|---|---|
| `bind_session` | `meshNodeId,controlUrl,hostname,authKey,stateKey` (64 lowercase hex characters for `stateKey`) | `{nodePublicKey,meshIp}`; pending node, not yet usable |
| `activate_session` | none; caller has completed Cloud confirm | `true` |
| `deactivate_session` | none | `true` after local drain |
| `dial_host` | `target` | `true`, then raw bytes |
| `sync_routes` | `routes` | exposure ID → preview URL map; unchanged entries keep their live streams, while removed, changed and conflicting entries drain; duplicates return `duplicate_binding` |
| `forward_start` | enabled HTTP or TCP `route` and `localPort` (`0` picks a free port) | `{address:"127.0.0.1:<port>"}`; keep IPC open to keep forwarding |
| `subscribe_events` | none | `true`, then NDJSON observations scoped to that session |

`target` is `{machineId,meshNodeId,headscaleNodeId,nodePublicKey,meshIp}`; `headscaleNodeId` is the decimal **string** from Cloud, not `meshNodeId`. Routes use the host route fields plus `target` and (HTTP only) `previewRoutePrefix`. Example target fragment: `{"headscaleNodeId":"42","nodePublicKey":"nodekey:<64-hex>","meshIp":"100.64.0.1"}`. Explicit forwards always send `protocol:"tcp"` in the 41601 header, even for an HTTP exposure. Browser previews send `protocol:"http"` and only match HTTP exposures. The preview sends `Host: localhost:<targetPort>` to the loopback app; it discards client `Forwarded` and `X-Forwarded-*` and sets trusted `X-Forwarded-For/Host/Proto`. Bad peer pins return `access_denied`; no other session is tried. Observations have `targetMachineId,targetMeshNodeId,observerSessionId,observerMeshNodeId,pathKind,derpRegionCode?,observedAt,sequence`; the subscriber reports only its own session's observations to Cloud.

## Verification boundary

`go test -v ./...` runs an in-process, task-local control/DERP fixture with independent real tsnet nodes and loopback apps, and deterministic lease ordering/expiry/admission controls. This is not the R0 Headscale/DERP acceptance run or V1's end-to-end Cloud, Rust, browser, and revocation timing validation.
