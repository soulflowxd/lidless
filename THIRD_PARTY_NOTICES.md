# Third-party notices

From v0.6.0, lidless is a Rust app. The release executable statically links these crates from [crates.io](https://crates.io). Copyright remains with their authors. Each crate is used unmodified under the license shown; where a crate offers a choice, lidless uses it under the MIT License. The license texts are in each crate's source repository, linked from its crates.io page.

| Crate | License |
| --- | --- |
| windows-sys, windows-targets, windows_x86_64_msvc | MIT OR Apache-2.0 |
| serde, serde_core, serde_json | MIT OR Apache-2.0 |
| time, time-core, deranged, num-conv, powerfmt | MIT OR Apache-2.0 |
| itoa | MIT OR Apache-2.0 |
| memchr | Unlicense OR MIT |
| zmij | MIT |

The build also uses serde_derive, proc-macro2, quote, syn and unicode-ident at compile time (MIT OR Apache-2.0; unicode-ident also Unicode-3.0). The Rust standard library is MIT OR Apache-2.0.

Releases through v0.5.x used [LibreHardwareMonitorLib 0.9.6](https://github.com/LibreHardwareMonitor/LibreHardwareMonitor) under the [Mozilla Public License 2.0](https://mozilla.org/MPL/2.0/); its license text is in the source repository under LICENSES/. v0.6.0 and later do not include it.
