# GPUI migration — G1–G4 implementation batch (partially complete)

[Archived execution plan](../../../plan/gpui-terminal/TASKS.md) · [Planning report](PLANNING.md)

- G1: Verified that GPUI 0.2.2 / Ghostty VT 1.0.1 built and created a window on macOS arm64. Created the Tauri source snapshot `/Users/dotdot/ddg-tauri-baseline.YUjoXV/source.tar.gz` and confirmed that it included the lockfile. Restoration was not tested.
- G2/G3: Implemented the PTY and Ghostty VT modules in independent Pi sessions and integrated them with GPUI. Three Rust tests passed: FIFO ordering, resize and shutdown; shutdown with a full queue; and split VT input, key encoding and OSC.
- G4: Wired up the default shell, independent tabs with selection, close and restart, the status sidebar, and drag-to-resize. Verified that a native window and its `-zsh` child process were created. Per-cell styling and selection, native IME, keyboard and VoiceOver accessibility, and equivalent process cleanup at shutdown were not complete.
- G5/G6: The migration gate was not met. It included hands-on Pi input and Korean IME tests, closing tabs and windows, and a recovery rehearsal. The default Tauri path and source were preserved; nothing was deleted or merged.
