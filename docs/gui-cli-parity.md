# GUI and CLI parity

The GUI calls the Rust APIs in-process. Compatibility actions explicitly invoke the selected vendor executable.

| CLI | Shared API | Previous GUI | GUI entry and options | Validation |
|---|---|---|---|---|
| `scan` | `AicDevice` | USB picker | Burn/Debug picker and Tools scan with JSON | Physical selector test |
| `usb-list` | `AicDevice::list_usb_devices` | Vendor list | Tools → List all USB devices, JSON | Build |
| `serial-list` | `UartDevice::list_ports` | Port picker | UART picker and Tools → List serial ports, JSON | Build |
| `burn` | `plan_burn`, `UpgDevice` | Modes fixed | Burn → Preview burn plan. Partition, no-updater, no-reset, USB device, UART port/baud/speed/auto-enter, force, erase media/tool and log file | Plan and mock wire tests |
| `info` | Image parser, `UpgDevice` | Image and device info | Burn → Image and toolbar → Device info over USB or UART | HWINFO unit tests |
| `uart-monitor` | `UartMonitor` | Terminal | Burn → UART, connect/send/enter upgrade, optional enter on connect, shared log export | UART simulator |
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

Verbose transport output appears in the GUI log. Structured diagnostic results support copy and JSON export. Copy the plan JSON directly from the burn preview. To export burn events, enable **Capture burn events as JSON** before previewing and use **Latest structured result** in Tools or Settings after the burn. Memory addresses accept the CLI's decimal, hexadecimal and `k`/`m` syntax.

## D213 Rootfs regression

1. Enter `aicupg usb 0` on the board and select its USB physical port in Burn.
2. Query Device info and verify `Boot stage: 1`, `Init mode: 0x1` and `spi-nand`. A zero Chip ID is valid here.
3. Open the image and leave only `ubiroot:rootfs` checked. Select **Partition upgrade** and **U-Boot (stage 1): skip RAM updater**.
4. Open **Preview burn plan** and verify mode `0x01`, `image.info` and the selected Rootfs target. Review the physical port and reset policy before confirming.
5. The worker revalidates the image snapshot and probes HWINFO before transmission. Retrying starts with a fresh preview and stage probe. Keep the same board connected to the selected port throughout.

The regression tests simulate the Linux image header and zero Chip ID and check that the burn skips the updater and reconnect. Real NAND writes, boot verification, USB re-enumeration on each OS and UART recovery on hardware are pending. Full-chip erase uses optional `upgcmd` and requires an explicit target and confirmation. Force upgrade is experimental. The legacy `auto_burn` preference now opens the preview when the selected physical USB port becomes ready. Each burn still requires confirmation.
