# Development

[Documentation](README.md) · [简体中文](../zh-CN/development.md)

## Build

Install [rustup](https://rustup.rs) to use the toolchain pinned in `rust-toolchain.toml`. On Debian and Ubuntu the CLI needs a C toolchain, `libusb-1.0-0-dev`, `libudev-dev` and `pkg-config`. The default `gui` feature also needs the Linux desktop dependencies from [CI](../../.github/workflows/ci.yml). On macOS use `brew install libusb`. Windows release builds use shared libusb through vcpkg. The egui GUI uses Glow and the Linux file dialog uses the desktop portal. Install `fonts-noto-cjk` if Chinese glyphs are missing on Linux.

```sh
cargo build --locked --release --bins
cargo build --locked --release --no-default-features --bin artinchip-flash
```

The CLI and GUI binaries are under `target/release/`.

## Software verification

```sh
cargo fmt --all -- --check
cargo check --locked --workspace --all-targets
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace --all-targets
cargo test --locked --no-default-features --all-targets
cargo check --locked -p artinchip-flash --no-default-features
cargo check --locked -p artinchip-flash --no-default-features --features usb
cargo check --locked -p artinchip-flash --no-default-features --features uart
python3 scripts/check_sdk_consumer.py
```

On Linux x86-64, CI runs the release CLI under `qemu-x86_64 -cpu Nehalem` with `--help`, `--version` and `scan --json`. It checks `ldd` and the CLI DEB's `Depends`, then verifies package installation, GUI startup under Xvfb and package switching on Debian 13. Update checks use Rustls with ring and the platform trust store.

The suite exercises fixed protocol vectors, firmware validation, command ordering, failure handling and CLI output using synthetic images and scripted transports. The external SDK check builds a separate Cargo project without USB, UART or GUI dependencies and runs a simulated partition upgrade through the public API.

## Hardware validation

CLI startup on Debian 13 x86-64 with a non-AVX Intel Celeron N3160 has been verified on physical hardware. CI builds and tests Intel macOS, Windows arm64 and Linux arm64 on GitHub-hosted runners. Physical hardware testing for these three variants is pending.

The D213 hardware checklist is pending. Use a recoverable board and known-good firmware. Record the host OS and build SHA, board and bootloader revisions, storage medium and firmware SHA-256. Collect the offline plan, exit status, event log and any serial console output.

1. Check USB discovery and explicit target selection with multiple devices. Verify reconnect at the same physical port. Check the offline plan and rejection of a corrupted image.
2. Verify the stage-1 partition upgrade selects `image.info` and the requested target. Verify the written partition and check that unrelated partitions retain their contents. Separately confirm the stage-0 USB burn, updater reconnect, device CRC and reboot.
3. Verify UART handshake, baud negotiation, updater handoff and reboot. Check GUI progress, cancellation, errors and the no-device state. Compare GUI and CLI results.
4. Verify cancellation and recovery after disconnect on the test board. Validate storage media and partition queries separately. Test vendor pre-erase only on a sacrificial board with a verified medium and pinned target.

## Release

Update the root application's `Cargo.toml` version and `Cargo.lock`. The SDK's version is managed independently. CI requires a tag of exactly `v` plus the application version and embeds the `stable` channel in that build. A push to `main` builds `nightly` and refreshes its assets unless the commit message contains `[skip nightly]`. Other builds use `development`. `--version` reports the commit and target alongside the channel, and the build ID can end in `-dirty` when tracked files are modified. The stable workflow uploads to a draft and publishes after the uploads complete. Reruns leave existing published assets in place.

## Commit messages

Use [Conventional Commits 1.0.0](https://www.conventionalcommits.org/en/v1.0.0/) with the subject `<type>(<scope>): <summary>`. Scope is optional. Use a short, lowercase English imperative phrase without a trailing period. Keep independently reviewable changes in separate commits.

- Use `feat` for features, `fix` for corrections, `docs` for documentation, `test` for tests, `ci` for workflows, `build` for packaging or dependencies, `refactor` for behavior-preserving changes, and `chore` for maintenance.
- Use scopes such as `cli`, `updater`, `gui`, `sdk` or `release`. Examples include `fix(cli): reject ambiguous USB targets` and `ci: build native arm64 packages`.
- After a blank line, use the body to explain the reason, compatibility impact or verification when useful. For an approved breaking change, add `!` before the colon and describe the impact and migration in a `BREAKING CHANGE:` footer.
- When intentionally skipping a nightly publication, put `[skip nightly]` on its own line in the body. CI checks the full commit message.

## Licensing and provenance

The Rust project, docs and authored assets use Apache-2.0. See [LICENSE](../../LICENSE) and [NOTICE](../../NOTICE). The Rust code implements wire layouts referenced in the [Luban-Lite bootloader and UPG sources](https://github.com/artinchip/luban-lite/tree/77fbe30dd2de366fae702ece84e1694153d94591). The parser uses firmware layout information from Luban-Lite's GPL-2.0-or-later `mk_image.py`. The distribution contains the independent Rust implementation and supports separately installed AiBurn tools.

The native `convert` command in `aic-upg-core` is an independent Rust implementation of the Luban-Lite board config, AIC.FW META layout, NAND page table and OOB interleave described by `mk_image.py` and the D13x bootloader sources. It reads the board config (`image_cfg.json`) that built the image and does not invoke the SDK's Python packer.

Native libusb is LGPL-2.1-or-later. Windows packages ship the replaceable DLL and `libusb-source.zip` with upstream source, license and the vcpkg port recipe. Linux and macOS use shared libraries. CI audits dependency licenses and ships `THIRD-PARTY-LICENSES.txt`, including Rust dependencies and embedded font terms. Use `python3 scripts/dependency_licenses.py --target <rust-triple> --output THIRD-PARTY-LICENSES.txt` to generate the attributions locally.
