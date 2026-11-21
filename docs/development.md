# Development and software verification

Use the Rust toolchain pinned in `rust-toolchain.toml`. On Linux install the native packages listed in the CI workflow. On macOS install libusb with `brew install libusb`. Windows release builds use shared libusb through vcpkg. Set `VCPKG_ROOT`, `VCPKGRS_DYNAMIC=1`, and `VCPKGRS_TRIPLET` for the corresponding `x64-windows` or `arm64-windows` library and make its `bin` directory available on `PATH`.

```sh
cargo fmt --all -- --check
cargo check --locked --workspace --all-targets
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace --all-targets
cargo build --locked --release --bins
cargo test --locked -p aic-upg-core
cargo check --locked -p artinchip-flash --no-default-features
cargo check --locked -p artinchip-flash --no-default-features --features usb
cargo check --locked -p artinchip-flash --no-default-features --features uart
python3 scripts/check_sdk_consumer.py
python3 scripts/dependency_licenses.py
```

The pre-migration macOS suite at `4a24d7a` passed 117 tests. CBW and UART fixed-byte checks and a command-order upgrade test were run against the original module layout before moving the code. The CLI assertions use text and JSON captured from that build with the synthetic `D213 Offline` image. These are software regression baselines. The tests use in-memory USB candidate sets, a UART peer, synthetic image bytes and scripted UPG transactions. The GUI worker tests run without a window or USB handle.

`check_sdk_consumer.py` builds a temporary Cargo project outside the workspace with an SDK path dependency and default features disabled. It checks that the dependency tree excludes USB, UART and GUI crates, then runs a simulated single-partition upgrade through the public API.

The CI matrix runs these checks on Windows, Linux and macOS. It checks for expected shared libusb linkage, builds the existing ZIP, tar.gz, MSI, Inno Setup, DEB and PKG outputs, extracts them and checks the packaged license and notice contents. A commit containing `[skip nightly]` runs the validation matrix without publishing to the existing nightly release. Versioned releases remain tied to their existing tag workflow.

Required transactions are tested for failure, including timeout and disconnection. Device-side CRC checking is asserted for the header-media path. Commands which intentionally allow a missing final status during reset retain that policy. Real USB claim and reconnect behavior, UART electrical and timing limits, bootloader storage handling, nonvolatile writes, final reboot and recovery are maintained in the [manual verification checklist](hardware-validation.md).
