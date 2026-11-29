# Requirements, assumptions, and design options

| Adopted | Rejected alternatives and impact |
|---|---|
| factor=`pct/100`; round the original value once | `BASE_UI_SCALE=0.81` (another 0.9 on top of the existing 0.9) or `0.80` would make 100% mean 0.81× or 0.80×, not the displayed scale. Do not multiply by 0.85 again at runtime. |
| One base for the whole UI and terminal | Shrinking only the terminal misses the target for the sidebar, modals, hit areas, and text density. Convert once in `overlay_panel`; do not add a second scale state to the view. |
| Keep the 50% minimum and 7px terminal font floor | Raising the minimum to 60% takes away users’ existing 50% option. Revisit 1x Korean text only based on live results; do not preemptively change the spec. |
| Honor the existing v2 percentage | Automatic 90→100 rewriting or v3 migration erases an existing choice and could damage other agent fields. Reset only at the user’s request. No new DB, lock, or forced recovery. |
| Integer base values only; measured character widths remain fractional | Keep the fallback calibration ratio at `8.43 @ 14px`. Using the new base 12 as denominator would leave default character width at 8.43. Do not change the SVG source, 512px safety limit, terminal protocol, or input coordinates. |

[Back to the planning report](../PLANNING.md)
