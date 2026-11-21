# GUI and CLI parity

The GUI calls the Rust APIs in-process. Compatibility actions explicitly invoke the selected vendor executable.

## Burn page layout

The earlier Burn page opened the full image header, META table and burn options by default. The first Glow redesign increased widget sizes and introduced a custom primary button. The current workflow retains physical port selection, direct burns, JSON events and path layout improvements. [Previous Burn page](screenshots/burn.jpg)

The current page shows USB/UART and the target together, a one-line firmware summary, the selected target partitions and the Start burn action. **Device details** shows identifiers and diagnostic state, including whether the upgrade protocol has been probed. **Firmware details** provides the raw header, full image validation and component extraction. **Configure partitions** presents size, medium, offset and CRC and disables editing for fixed components. **Advanced options** holds upgrade mode and stage, reset, UART parameters, burn logs, event capture, force upgrade and one-shot erase. Force and erase require an explicit confirmation with the pinned target. [Current Burn page](screenshots/burn-simple.png)

The resizable log pane starts closed and provides copy, save and clear. While a burn runs, progress and cancellation remain available when switching pages. The controls use egui's built-in light and dark themes. The previous configuration format and all debug, storage, AiBurn, environment, driver, update and statistics workflows remain available.

Visual review on macOS used the native Glow window at 1120×760, 800×600 and 480×420 logical pixels at 2× scale. The review covered light and dark mode, English and Simplified Chinese, an empty form, a validated synthetic image, simulated progress, failure and cancellation, and the firmware, partition and destructive-operation dialogs. Windows and Linux rendering and physical device operations remain pending.

## Feature mapping

| CLI | Shared API | Previous GUI | GUI entry and options | Validation |
|---|---|---|---|---|
| `scan` | `AicDevice` | USB picker | Burn/Debug picker and Tools scan with JSON | Physical selector test |
| `usb-list` | `AicDevice::list_usb_devices` | Vendor list | Tools → List all USB devices, JSON | Build |
| `serial-list` | `UartDevice::list_ports` | Port picker | UART picker and Tools → List serial ports, JSON | Build |
| `burn` | `FlashJob`, `PreparedFlash` | Modes fixed | Burn → Start burn, Partitions → Configure and Advanced options. Tools → Offline burn plan supports JSON export. | Plan and mock wire tests |
| `info` | Image parser, `UpgDevice` | Image and device info | Burn → Firmware details and Device details → Device info over USB or UART | HWINFO unit tests |
| `uart-monitor` | `UartMonitor` | Terminal | Burn → UART → UART monitor, connect/send/enter upgrade, optional enter on connect, shared log export | UART simulator |
| `env-check` | `environment_report` | Tools, synchronous | Tools → Environment check, optional current image, log export | Build |
| `install-usb-access` | `install_driver` | Tools, synchronous | Tools → Driver | Build, privileged install pending |
| `write` | `UpgDevice::write_memory` | Compatibility | Debug → Write memory file, skip, max length, confirmation | Wire and range tests |
| `read` | `UpgDevice::read_memory` | Compatibility | Debug → Save memory, address, length and output | Wire test |
| `writel` | `UpgDevice::write_memory` | Compatibility | Debug → Write word, address/value, confirmation | Wire test |
| `readl` | `UpgDevice::read_memory` | Compatibility | Debug → Read word | Wire test |
| `exec` | `UpgDevice::exec_address` | Compatibility | Debug → Execute address, confirmation | Wire test |
| `hexdump` | `format_hexdump`, `UpgDevice` | Compatibility | Debug → View memory, copy/export | Formatter test |
| `fill` | `UpgDevice::fill_memory` | Compatibility | Debug → Fill bytes, value 0–255, confirmation | RAM mock |
| `clear` | `UpgDevice::fill_memory` | Compatibility | Debug → Zero memory, confirmation | RAM mock |
| `memtest` | `UpgDevice::memtest_memory` | Compatibility | Debug → Test and restore RAM, rounds and confirmation | RAM mock |
| `shcmd` | `UpgDevice::run_shell` | Compatibility | Debug → Bootloader shell, confirmation | Command length test |
| `log` | `UpgDevice::get_device_log` | Info with log or compatibility | Debug → Read device log, copy/export | Build |
| `stats` | `burn_stats` | Statistics | Settings → Statistics, clear and JSON | Persistence tests |
| `sd-list` | `sdcard::list_disks` | Read-only list | Tools → Physical disks, JSON | Three platform parser fixtures |
| `update` | `update` | Channel/check/open | Settings → stable/nightly, check, open page, JSON | Channel and output tests |

Verbose transport output appears in the GUI log. Structured diagnostic results support copy and JSON export. To export burn events, enable **Capture burn events as JSON** before starting and use **Latest structured result** in Tools or Settings after the burn. Memory addresses accept the CLI's decimal, hexadecimal and `k`/`m` syntax.

## D213 Rootfs regression

1. Enter `aicupg usb 0` on the board and select its USB physical port in Burn.
2. Open **Device details**, query **Device info** and verify `Boot stage: 1`, `Init mode: 0x1` and `spi-nand`. A zero Chip ID is valid here.
3. Open the image and leave only `ubiroot:rootfs` checked in **Configure partitions**. Under **Advanced options**, select **Partition upgrade** and **U-Boot (stage 1): skip RAM updater**.
4. For an offline check, run `artinchip-flash burn <image> --plan --json --partition ubiroot:rootfs --no-updater` and verify mode `0x01`, `image.info` and the selected Rootfs target.
5. Check the selected physical port and reset policy, then click **Start burn**. Each attempt validates the image and probes HWINFO before transmission. Keep the same board connected to the selected port throughout.

The regression tests simulate the Linux image header and zero Chip ID and check that the burn skips the updater and reconnect. Real NAND writes, boot verification, USB re-enumeration on each OS and UART recovery on hardware are pending. Full-chip erase uses optional `upgcmd`. For erase before burning, enable the one-shot erase option and click **Erase all and burn**. The device must report matching storage before the tool runs. Force upgrade is experimental. The legacy `auto_burn` key is preserved for configuration compatibility. A scan selects a device but never starts a burn.

The furnished `d213ecv-demo128-nand.img` Rootfs-only image also passed the offline `burn --plan --json --partition ubiroot:rootfs --no-updater` check. Mode `0x01` selects `image.info` (2,048 bytes) and `image.target.rootfs` (4,698,112 bytes, `spi-nand`, CRC `ecf39547`).
