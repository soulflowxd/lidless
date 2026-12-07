# Contributor guide

Read [CLAUDE.md](CLAUDE.md) too. It points back here so Codex and Claude share these instructions.

- Keep lidless a tray-only Windows app. Right-click opens the compact menu; Quit must restore the saved lid actions.
- Manual Keep awake and Auto agent detection are independent requests. The timer only ends the manual request. Battery and thermal guards pause either request. There is no input guard or privacy cover (removed in v0.6.0); use Win+L to lock Windows.
- Do not claim a temperature is known if the sensor is unavailable. The thermal guard reads the Windows ACPI thermal zone, not a CPU die sensor; label it that way. When the thermal guard is off, do not poll the sensor. Do not claim remote or ordinary chat activity can be detected from local session files.
- lidless is a Rust app (stable toolchain, MSVC target, static CRT). Check with `cargo clippy --all-targets -- -D warnings` and `cargo test`; build with `cargo build --release` and copy `target/release/lidless.exe` to `dist/lidless.exe`. Keep memory low: no background menu rebuilds, no repaint timers, one watchdog process per tray process, and incremental journal reads.
- The installer is built with Inno Setup from `installer/lidless.iss`. CI produces both portable and installer files.
- Keep `docs/lidless-preview.png` and the Publik listing image as an actual capture of the current right-click tray menu. Update the capture when menu items change; do not replace it with a generated illustration. Include the current capture with listing-focused releases.
- New original contributions from v0.4.0 use PolyForm Noncommercial 1.0.0. Older MIT releases retain their prior grant. Keep THIRD_PARTY_NOTICES.md current with the Rust crates linked into releases. Do not copy the inspiration project's icon.
