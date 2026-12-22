# iroh mesh probe (throwaway LAN experiment)

Uses `iroh` and `iroh-relay` 1.7.0. No production DDG integration, terminal attach UI, shell forwarding, or session creation. Run only against an existing disposable DDG session with an idle POSIX shell (for example, `bash --noprofile --norc`), a clean environment, and no other writers. `ddg` must be on the host process's `PATH`; `-H local` refers to the machine running `mesh-poc host`, even if that machine is remote to the client.

```sh
cd experiments/mesh-poc
export CARGO_TARGET_DIR="$PWD/target"
cargo build --locked
cargo test --locked
bin="$PWD/target/debug/mesh-poc"
```

Generate a separate key for each endpoint (`openssl rand -hex 32`), store each as `POC_KEY` only in that endpoint's environment, and run `"$bin" id` with each key to get its lowercase hex public ID. Register the **iroh** host/operator ID pair with the separate lease service. Generate a separate `POC_TOKEN` the same way and give it to the lease service and the local `host`/`revoke` commands only. Do not share the endpoint secrets with the relay.

### Run

With the public IDs and addresses set in the environments that need them (example addresses below, replace with your LAN IPs):

```sh
# Relay machine: HTTP only, bound to this interface, admits only these authenticated IDs.
"$bin" relay 192.168.1.20:48881 "$HOST_ID" "$OPERATOR_ID"

# Host machine: host POC_KEY, POC_TOKEN, and existing disposable session ID.
"$bin" host 192.168.1.21:48882 http://192.168.1.20:48881 "$TEST_SESSION"

# Operator machine: same operator POC_KEY for both runs.
"$bin" client "$HOST_ID" 192.168.1.21:48882 http://192.168.1.20:48881 direct First
"$bin" client "$HOST_ID" 192.168.1.21:48882 http://192.168.1.20:48881 relay Second --wait

# On the host, after the waiting client prints its proof (same POC_TOKEN).
"$bin" revoke
```

The endpoint address lookup is disabled. `direct` supplies only the host UDP address with relays disabled; `relay` supplies only the custom relay and removes all QUIC IP transports from the client. The client prints the actual selected QUIC transport address and its stream-frame counters after the proof; it fails if the selected transport does not match the requested mode. Both probes should report the same `pty_pid` and an incremented `counter`. The label is 1–64 ASCII alphanumeric characters. It never enters the PTY: the host sends a fixed counter/printf command with a fresh marker and extracts only the matching numeric result. A DDG restart is fenced by the run generation, not recovered automatically.

### Authorization and revocation

The external service must expose `GET http://127.0.0.1:48761/lease/{host}/{operator}` on the host. IDs come from iroh authentication, not the request payload. Only HTTP 204 with `Authorization: Bearer $POC_TOKEN` grants access. The first check is before accepting the probe stream. The host rechecks on a 300 ms schedule for the lifetime of the connection, even after returning the proof to an idle client. It denies on errors, timeouts (300 ms), and all other statuses, without proxying or following redirects. `revoke` sends a bodyless `POST /revoke` with the same bearer auth. An idle `--wait` client should exit successfully on QUIC close code `2`, reason `revoked`; a reconnect should be denied. Losing the lease service also closes an active connection with `revoked`. Revocation does not undo a probe already written to the local PTY.

The LAN relay URL is plaintext HTTP for the private LAN experiment only; the peer-to-peer QUIC connection still authenticates and encrypts the probe.

### Opt-in WAN NAT experiment (IPv4)

Use machines on separate networks and supply each machine's **own** physical LAN interface's RFC 1918 address and an unused UDP port. Only that IPv4 UDP socket is bound; there is no wildcard or Tailscale-address bind. This does not override OS routing (for example, a VPN exit node); disable such routes for the experiment.

```sh
# Host: keep POC_TOKEN and the same disposable shell/lease requirements.
"$bin" wan-host 192.168.1.21:48882 "$TEST_SESSION"

# Operator: copy the id and relay URL printed by wan-host, not the host's LAN IP.
"$bin" wan-client "$WAN_HOST_ID" 192.168.2.12:48882 WanProbe "$WAN_HOST_RELAY"
```

Both commands generate fresh in-memory iroh keys (they ignore `POC_KEY`). The client prints its operator ID and pauses before dialing. Register the printed host/operator pair with the lease service, then press Enter in the client. Restarting either endpoint requires a new registration. No custom relay is needed. The host prints ready after connecting to a default public iroh relay. Endpoint DNS publication and lookup are disabled; ordinary DNS resolution of the relay hostnames still applies.

After Enter, the client allows relay rendezvous and QUIC address discovery and waits at most 35 seconds, including the initial dial, for a selected public IPv4 peer path. If none is selected, it exits without sending a probe. Success requires the same selected public IP path before and after the probe and a positive increase in its STREAM counters in both directions, accounting for all STREAM frames on that connection. A mixed-path probe fails verification and may already have incremented the PTY counter. A relay-only result is not success.

Local build and unit checks do not cover live DDG/lease/QUIC integration, NAT traversal, or Linux cross-builds.
