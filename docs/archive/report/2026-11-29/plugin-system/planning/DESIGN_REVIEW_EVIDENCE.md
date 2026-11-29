## 2. Design options and review evidence

In C–E, Neon wrote and revised CLI and GPUI UX and ASCII mockups, presentation/network and storage contracts, unit tests, and live scenarios. The design reuses the shared parser and a policy-specific archive configuration, preserving product updater behavior without linking HTTP into the host. Rather than using a database, it serializes replacements with one writer per machine and per-name revisions and tombstones. Administrative writes use a separate admin socket instead of the general-purpose host.sock. Explicit subscriptions preserve older clients rather than inserting new events into the existing catalog. A separate palette reuses existing peek/lease patterns instead of replacing the built-in GPUI launcher.

The **design review history** below comes from a Pi Astra high in a separate context, comparing actual call paths with the documents. Counts show remaining items to fix in each revision, not cumulative vulnerability totals.

| Review stage | Remaining | Fixes and evidence of closure |
|---|---|---|
| Draft | P0 **3** / P1 **13** / P2 **3** | Recorded counterexamples ranging from who and what were approved and plugin PTY identity to recovery, legacy wire compatibility, and presentation. Approval withheld. |
| v2 | P0 **2** / P1 **7** / P2 **1** (R1–R10) | Incorporated changes including admin separation. Sent frozen-copy/mutable-link binding, final spawn and restart, and checks on CAS, fairness, visibility, and attribution back for review. |
| v3 | P0 **0** / P1 **5** | Closed R1/R5/R8/R9/R10. Remaining: R2 restart versus revocation, R3 final CAS failure, R4 daemon autostart before approval, R6 out-of-order deltas, and R7 starvation of the last event without saturation. |
| v4 | **P0 0 / P1 0 · Design approved** | R2 holds the shared restart lock through the catalog update. R3 uses per-name tombstones, reaps failed candidates, and restores the previous generation. R4 keeps inspect-readonly from starting the daemon. R6 uses FIFO and a monotonic watermark with a fresh query. R7 yields after at most eight priority items even when only one event is pending. The D/UI/TESTS status lines agree with the final independent review verdict. |

Closure confirms that the design defects were addressed. It does not mean operator trust has been strengthened into actual isolation between human identities, or that implementation tests passed. After v4 approval, F/G made no changes to requirements, design, or required verification and added no out-of-scope features. I3/I5 include Holder/Unix/Windows paths that appear broader than the original proposal because omitting token issuance only in the upstream host cannot guarantee the final inherited environment or restart behavior (R2).
