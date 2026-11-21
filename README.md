# artinchip-flash

Cross-platform CLI/GUI flasher for ArtInChip SoCs. Communicates with the
device over USB (CBW/CSW-based UPG protocol) or over UART (framed transport
tunnelling the same UPG protocol), reverse-engineered from the Luban-Lite SDK.

## Build

The repository pins Rust 1.98.1 in `rust-toolchain.toml` for local builds and all three GitHub Actions runners. Use `cargo build --locked --release --bins` with the checked-in `Cargo.lock`. The GUI uses eframe/egui 0.37 and rfd 0.18. OpenGL via Glow is the only enabled renderer. Linux uses the desktop file portal and supports both X11 and Wayland. Install a CJK font such as `fonts-noto-cjk` if the OS font set lacks Simplified Chinese.

## Rust SDK

Use the `artinchip-flash` crate at `crates/artinchip-flash` for firmware parsing, validation, upgrade plans, flashing and device queries. Disable default features for a software-only integration, or enable `usb` and `uart` individually. See the [SDK guide](docs/sdk.md), [architecture](docs/architecture.md) and [development checks](docs/development.md).

Install [rustup] to use the pinned toolchain.

Platform notes:

- Windows: the GUI can install a WinUSB binding for VID `33C3`, PID `6677`
  through `pnputil` with UAC elevation.
- Linux: install the native build dependencies for libusb, for example
  `libusb-1.0-0-dev`, `libudev-dev`, and `pkg-config` on Debian/Ubuntu. The
  GUI can install a udev rule for non-root USB access.
- macOS: install Rust and, when needed by your toolchain, `libusb` through
  Homebrew. No kernel driver install is normally required.

```sh
cargo build --locked --release
```

The CLI binary is placed at `target/release/artinchip-flash`.

To build the GUI:

```sh
cargo build --locked --release --bin artinchip-flash-gui
```

The GUI binary is placed at `target/release/artinchip-flash-gui`.

[rustup]: https://rustup.rs

## Installers

Nightly builds publish both portable archives and native installers:

- Windows: `artinchip-flash-windows-x64-setup.exe` is the recommended installer with
  a full setup wizard and completion page. `artinchip-flash-windows-x64.msi` is also
  published for MSI-based deployment. Both install the CLI, GUI, README, Start
  Menu shortcuts, and appear in Windows Apps/Programs as
  `artinchip-flash ArtInChip Flasher`. `artinchip-flash-windows-x64.zip` is the portable
  package.
- macOS: `artinchip-flash-macos-arm64.pkg` installs `artinchip-flash-gui.app` to
  `/Applications` and the CLI to `/usr/local/bin/artinchip-flash`.
  `artinchip-flash-macos-arm64.tar.gz` is the portable package.
- Linux: `artinchip-flash-linux-x64.deb` installs the CLI/GUI to `/usr/bin`, adds a
  desktop entry, and installs the udev rule for `33c3:6677`.
  `artinchip-flash-linux-x64.tar.gz` is the portable package.

Unsigned macOS and Windows installers may show the normal first-run security
prompt until signing/notarization is configured.

## Usage

```
artinchip-flash scan          # list connected ArtInChip USB devices
artinchip-flash usb-list      # list every USB device seen through libusb
artinchip-flash serial-list   # list serial ports usable for UART updates
artinchip-flash info          # query connected USB device (HWINFO, storage media)
artinchip-flash info <img>    # parse .img file header and META entries
artinchip-flash info --uart /dev/ttyUSB0        # query a device over UART
artinchip-flash env-check [img]        # check config, USB access, optional image, and conflicting services
artinchip-flash install-usb-access     # install WinUSB binding or Linux udev rule
artinchip-flash burn <img>    # burn firmware image to device over USB
artinchip-flash burn <img> --no-reset  # burn without resetting
artinchip-flash burn <img> --uart /dev/ttyUSB0                 # burn over UART
artinchip-flash burn <img> --uart auto --speed 1500000         # probe ports, then switch baud
artinchip-flash uart-monitor /dev/ttyUSB0                      # interactive UART console
artinchip-flash uart-monitor /dev/ttyUSB0 --enter-upg          # trigger upgrade mode, then monitor
artinchip-flash stats [--clear]        # per-day burn statistics (success/failure/cancelled)
artinchip-flash sd-list                # list physical disks read-only (boot-card target check; no writes)
artinchip-flash update [--channel stable|nightly] [--open]      # check GitHub Releases for updates
```

Global flags: `--verbose` (transport-level CBW/CSW + UART framing logs,
also `ARTINCHIP_FLASH_VERBOSE=1`), `--json` (machine-readable `scan`,
`usb-list`, `serial-list`, `stats`, `sd-list`, `update`; `update` exits `10` when newer;
`burn` progress events carry `elapsed_secs`/`rate_bps`).

`burn` shows live rate and elapsed time on both CLI and GUI. `Ctrl+C` (CLI) or Stop (GUI) requests cancellation at a transfer boundary (CLI exit code `130`). `burn --force-upgrade` selects experimental `BURN_IMG_FORCE` mode without a post-burn reset. `burn --erase-all` requires every target component to be selected, an explicit `--device` or `--uart PORT`, and the expected media reported by the board. It runs installed `upgcmd flasherase` before reopening the pinned target for the native burn.

## OS-only partition updates

```sh
# Validate the image and print the exact component plan (no device I/O)
artinchip-flash burn firmware.img --partition os --plan
artinchip-flash burn firmware.img --partition os --plan --json

# Update only image.target.os (BROM upgrade mode, updater included)
artinchip-flash burn firmware.img --partition os

# Device already in the vendor bootloader upgrade mode (aicupg gotobl)
artinchip-flash burn firmware.img --partition os --no-updater
```

`--partition` accepts repeatable or comma-separated component names (`os`,
`image.target.rootfs`) or the exact META partition value (`ubiroot:rootfs`).
Explicit selection sends `UPG_MODE_PARTITION_UPGRADE`. With no explicit
selection, RT-Thread images default to `spl,env,os`. Luban Linux images
with name-only target META default to all packaged targets.

Linux images use `image.info` to tell U-Boot which storage medium to
initialize. The host sends the original META to preserve MTD partition lists
such as `env;env_r` and UBI destinations such as `ubiroot:rootfs`.

Important: the D213 bootloader only stores/logs the mode byte
(`aicupg_set_upg_cfg` in `upg_main.c`); the **component list sent by the host**
is what limits the writes (`set_fwc_meta_cmd_end` resolves only the FWC's
partition and `nand_fwc_start` parses only that partition string).  The plan is
validated up front: META magic/name, image bounds, CRC32, unknown/duplicate
partitions and zero targets are rejected before any device I/O.

`--device <port-path|bus:address>` selects one physical device; multiple
matching devices are rejected.  Reconnects re-select the same stable port path
and never fall back to a different board.

`--no-updater` is for a device already in the vendor bootloader upgrade mode
(`aicupg gotobl`); it skips the RAM updater payload and writes `image.info`
plus the selected targets directly.

Hardware note (D213EC-DEMO-V4-0): OS-only write completed in about 42 s.
`env` and the first `os` block matched the image CRCs, and the `spl`/`env`
CRCs were identical before/after two OS-only runs.  `rodata`/`data` are NFTL
and are not readable with the linear `aic_nand_read_part` command, so they
are reported as not verified; the plan never selects them.

## Updates

Stable checks query GitHub Releases for semver `v*` tags (prereleases
skipped); nightly reports the floating `nightly` page. Push a `v*` tag to
publish a stable release — until then `update` tells you to create one.
Portable checkouts download the matching archive from the release page;
installer locations (`Program Files`, `/usr/bin`, `/Applications`) re-run
the matching `msi/setup/deb/pkg` instead of replacing binaries. The GUI
Settings tab has channel + auto-check (24h throttle) + check-now.

## Docs (中文文档)

- [`docs/使用指南.md`](docs/使用指南.md) — 安装、烧录、设置、常见问题
- [`docs/与AiBurn功能对照.md`](docs/与AiBurn功能对照.md) — 官方功能对照与路线图
- [`docs/更新机制.md`](docs/更新机制.md) — 更新通道与发版流程
- [`docs/eFuse分析与实现.md`](docs/eFuse分析与实现.md) — eFuse Bank 表、命令证据与实现状态
- [`docs/擦写模式对照.md`](docs/擦写模式对照.md) — 数据擦写六操作与 bulk 会话的完整对照
- [`docs/启动卡设计.md`](docs/启动卡设计.md) — 启动卡写卡风险与路线（当前仅只读枚举）

## UART firmware update

The device bootloader must be built with UART upgrading enabled
(`CONFIG_AICUPG_UART_ENABLE=y`, which selects `AIC_UART_DRV`). The board in
this repository already ships this in
`target/configs/d21x_d70t-128-nand_baremetal_bootloader_defconfig`.

Enter UART upgrade mode on the device with one of:

- `aicupg gotobl` on the running application console (reboots to the
  bootloader; UART mode is selected when no USB host is attached), or
- `aicupg uart 0` on the bootloader console.

The tool can also do this automatically: when the UART upgrade protocol does
not answer, it sends `aicupg gotobl` and `aicupg uart 0` to the console and
then waits for the device, answering `AIBURNFORCE` / `AIBURNID` boot keywords
so a board that is power-cycled or reset during the wait can also enter
upgrade mode. Auto-enter is enabled by default and can be disabled with
`--no-enter-upg` (CLI) or the GUI checkbox.

Then run:

```sh
artinchip-flash serial-list
artinchip-flash burn firmware.img --uart /dev/ttyUSB0
# macOS ports are usually /dev/cu.usbserial-XXXX
```

Options:

| Option | Meaning |
|--------|---------|
| `--uart <PORT>` | Serial port, or `auto` to probe every port |
| `--baud <BAUD>` | Initial baudrate used to reach the bootloader (default 115200) |
| `--speed <BAUD>` | Negotiate a higher baudrate via `SET_UART_ARGS` before burning |
| `--no-enter-upg` | Do not try to trigger UART upgrade mode automatically |

An interactive console is available for manual bring-up:

```sh
artinchip-flash uart-monitor /dev/ttyUSB0
# type a line and press Enter to send it, Ctrl+C to exit
artinchip-flash uart-monitor auto --enter-upg
```

`uart-monitor` also answers `AIBURNFORCE` / `AIBURNID` boot keywords, so you
can start it, power-cycle the board, and watch it request upgrade mode.

UART transfer is stop-and-wait framed (short `SOH` / long `STX` frames with
CRC16-CCITT), so it is slower than USB; `--speed` can significantly reduce
burn time when your adapter supports it.

## GUI

The GUI implements the AiBurn-compatible workflow natively. It stores its own
configuration under the platform user configuration directory:

- Windows: `%APPDATA%\artinchip-flash\config.ini`
- macOS: `~/Library/Application Support/artinchip-flash/config.ini`
- Linux: `$XDG_CONFIG_HOME/artinchip-flash/config.ini` or
  `~/.config/artinchip-flash/config.ini`

If an official `C:\ArtInChip\AiBurn\AiBurn.ini` exists on Windows it can still
be imported for compatibility, but the core burn flow does not require the
official package.

```sh
cargo run --bin artinchip-flash-gui
```

See the [22-command GUI parity matrix](docs/gui-cli-parity.md) for entry points, options, and verification status. For a D213 already in U-Boot upgrade mode, use **Device → Details → Device info**, then select `ubiroot:rootfs` under **Partitions → Configure**. Under **Advanced options**, choose **Partition upgrade** and **U-Boot (stage 1): skip RAM updater**. Use `burn --plan --json --partition ubiroot:rootfs --no-updater` with the image to verify mode `0x01` offline.

Scanning selects a sole ArtInChip USB device automatically and remembers a manually selected physical port across rescans. **Start burn** validates the image and probes the device's boot stage before writing. The action and progress stay visible while you scroll. Use **Show logs** to open the resizable log pane. Settings can follow the system theme or select light or dark.

**Tools → Offline burn plan** shows the plan for the current image and burn options and supports JSON export.

![Burn tab showing a validated synthetic D213 image with no device attached](docs/screenshots/burn-simple.png)

<details>
<summary>Native debug and storage tools</summary>

![Debug tab showing native memory and register operations](docs/screenshots/debug.png)

![Tools tab showing read-only storage inspection and offline erase planning](docs/screenshots/storage.png)

</details>

Normal burning, inspection, UART and memory debugging use the native Rust backend. Full-chip erase, eFuse and other vendor-specific actions use the optional Compatibility backend. Storage media and partition queries use native UPG. Geometry probing and force upgrade are experimental. The erase calculator is offline. See [storage validation](docs/storage-validation.md).

ADB upgrade entry can use the executable selected in Settings or Android Platform Tools on `PATH`. Use the project [中文使用指南](docs/使用指南.md) for the supported workflow.

Implemented GUI features:

- USB discovery and device info for VID `0x33C3`, PID `0x6677`, with physical port pinning for burning.
- Native USB/UART debug operations and structured diagnostic JSON export.
- Transport selector (USB or UART) with serial port list/refresh, initial
  baudrate and optional max baudrate negotiation.
- UART interactive monitor: stream device console output, send commands,
  trigger upgrade mode (`aicupg gotobl` / `aicupg uart 0`) with one click, and
  auto-enter upgrade mode when the protocol does not answer.
- AiBurn-compatible image loading, header display, image history, component
  table, component extraction, and target partition selection.
- AiBurn-style online burn flow with updater stage, reconnect wait,
  `FULL_DISK_UPGRADE`, `image.info`, selected target components, upgrade end,
  progress events, CRC checks, and optional reset; GUI shows live rate/elapsed
  plus a Stop button, CLI supports `Ctrl+C` cancel.
- Burn options: experimental force-upgrade mode (`BURN_IMG_FORCE`, no reset)
  and pre-burn full-chip erase via the official `upgcmd flasherase` backend
  (GUI checkboxes, CLI `--force-upgrade` / `--erase-all`).
- Standalone environment check for USB access, config directory writability,
  selected image parsing, driver readiness, and conflicting-service detection
  (Windows `sc query` for VMware/VirtualBox USB holders with manual fix hints).
- Burn statistics: per-day success/failure/cancelled counters in
  `burn_stats.json`, shown in the Settings tab and via CLI `stats`.
- Read-only physical-disk probe for boot-card target confirmation
  (CLI `sd-list`, Tools page button; writing boot cards still needs official
  AiBurn, see `docs/启动卡设计.md`).
- Built-in USB access setup: Windows WinUSB INF installation through `pnputil`,
  Linux udev rule installation, and macOS no-driver status reporting.
- Settings compatible with the original `AiBurn.ini` fields:
  `auto_burn`, `is_verbose`, `read_device_log`, `adb_scan`, `retry_cnt`,
  `block_err_log`, `burn_timeout`, `language`, `image_path`, and
  `selected_parts`; plus `transport`, `serial_port`, `serial_baud`, and
  `serial_speed` for UART updates.
- Real GUI internationalization with Simplified Chinese (`zh_cn`) and English
  (`en`), controlled by the `language` setting.
- An advanced tools page. Native environment check and driver install are
  built in; `upgcmd.exe` remains available as an optional compatibility
  backend for advanced commands not yet migrated.

On Windows the optional compatibility path defaults to `C:\ArtInChip\AiBurn`.
On macOS and Linux it is empty by default. If you provide a compatibility
directory there, the GUI looks for `upgcmd` rather than `upgcmd.exe`. Normal
image parsing and online burning work without that directory.

The same standalone checks are available without the GUI:

```sh
artinchip-flash env-check firmware.img
artinchip-flash install-usb-access
```

### Linux USB permissions

For non-root access, install the udev rule from the GUI Driver button or run
the equivalent manually:

```sh
sudo tee /etc/udev/rules.d/99-artinchip-flash.rules >/dev/null <<'EOF'
SUBSYSTEM=="usb", ATTR{idVendor}=="33c3", ATTR{idProduct}=="6677", TAG+="uaccess", MODE="0666"
EOF
sudo udevadm control --reload-rules
sudo udevadm trigger
```

Reconnect the device after installing the rule.

### macOS USB notes

No kernel driver is normally required. If the device opens in the GUI but a
transaction times out immediately, reconnect the board and close other USB
debugging tools before retrying.

`scan --json` keeps three states separate: `enumerated` (libusb can see the
device), `ioreg_ready` (macOS IOKit configuration/interface view), and
`protocol_ready` (only set after a real interface claim and UPG query). IOKit
state is diagnostic only and never blocks a libusb open attempt. If the open
fails, the error includes the raw rusb/libusb code plus configuration and
active-descriptor diagnostics.

### Examples

```sh
# Scan for devices
artinchip-flash scan

# Inspect a firmware image
artinchip-flash info firmware_d21x_demo128-nand.img

# Flash the device
artinchip-flash burn firmware_d21x_demo128-nand.img
```

### Typical burn output

```
Image: artinchip d21x_demo128-nand v1.0.0 (4 components, 8388608 bytes)
  Magic:        AIC.FW
  Init mode:    0x0
  Current mode: 0x4
  Boot stage:   2
  Chip ID:      ...
Setting upgrade mode to FULL_DISK_UPGRADE...
  Meta: SPL (offset=0x800, size=131072, crc=0x...)
    Block size: 2048
    SPL: 131072/131072 (100.0%)
    CRC OK (0x...)
  Meta: U-Boot (offset=0x20800, size=524288, crc=0x...)
    ...
Burn completed successfully!
Device reset.
```

## Protocol

The wire formats follow the public Luban-Lite UPG headers and bootloader sources, supplemented by observed tool output for compatibility. The firmware layout also follows the SDK's image generator. See [reference licenses](docs/licensing.md).

| Layer | File | Notes |
|-------|------|-------|
| Transport (USB) | `trans_rw_data.c`, `usbupg.h` | CBW (USBC, 31 B) / CSW (USBS, 13 B), EP 0x02/0x81 |
| Transport (UART) | `upg_uart.c` | `SOH`/`STX` framing, CRC16-CCITT, ACK/NAK, `DC1_SEND`/`DC2_RECV` |
| Application | `aicupg.h` | cmd_header (UPGC, 16 B), resp_header (UPGR, 16 B) |
| Commands | `basic_cmd.c`, `fwc_cmd.c` | GET_HWINFO, SET_FWC_META, SEND_FWC_DATA, SET_UART_ARGS, ... |
| Image | `mk_image.py` | 2048 B header (AIC.FW), 512 B META entries |

- VID = `0x33C3`, PID = `0x6677`
- Bulk endpoints, no alternative setting
- Checksum: `magic + (reserved<<24|cmd<<16|ver<<8|protocol) + data_length`
- UART: 8N1, device sends `CAN` on init, host polls `SIG_C` and waits for `ACK`;
  each logical buffer (CBW, payload, data, CSW) switches direction first
  (`DC1_SEND` to send, `DC2_RECV` to receive)

## License

Project code and assets are licensed under the [Apache License 2.0](LICENSE). See [licensing](docs/licensing.md) for protocol references and third-party terms.
