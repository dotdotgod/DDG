# DDG patch to GPUI 0.2.2

Source: [crates.io gpui 0.2.2](https://crates.io/crates/gpui/0.2.2), SHA-256 `979b45cfa6ec723b6f42330915a1b3769b930d02b2d505f9697f8ca602bee707`. Apache-2.0; see `LICENSE-APACHE`.

DDG skips the one-second post-input keepalive for unchanged scenes on all platforms. Dirty or forced redraws, pending presentations, and explicit platform presentation requests (such as X11 expose events) still follow GPUI’s original logic.

Only the sources and resources required to build the dependency are included. When updating GPUI, re-evaluate the `src/window.rs` patch against the new frame scheduling logic.
