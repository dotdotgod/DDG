# Results by Role and Verification Level

[Windows and Linux installers planning report](../PLANNING.md)

| Scope | Result | Evidence and limits |
|---|---|---|
| A–B Astra high | Investigated requirements, data, and validation; confirmed user decisions | The configuration lookup returned `docs/plan/**` for `active-task-intent`. Checked existing release, updater, SSH, and daemon contracts against the source. No installation tests on real systems. |
| C–E Neon / separate Astra | Neon design and technical review closed with PASS | Astra’s security, permission, and lifecycle counterexamples were reviewed in a separate context; Neon revised the design and reassessed it. Every ID in §6 maps to Appendix A. The original handoff said ‘17건’ (‘17 items’), but the table actually contains **19 IDs**: S1–4/W1–3/L1–2/O1–2/I1–4/R1–4. The tally differed; no items were omitted and no verdicts were added. PASS applies only to the design. |
| F–G Astra high | Completed the task cards, preserved the design and review, and completed the report and index | No feature or trust-policy changes after the final design. Checked document contents, original text, links, and change boundaries. No Sol session was created. No implementation batch or platform pass was reported. |
