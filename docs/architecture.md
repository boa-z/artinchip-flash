# Architecture

| Package | Responsibilities | Dependencies |
| --- | --- | --- |
| `aic-upg-core` | AIC.FW header and META parsing, component boundaries and CRC32, CBW/CSW and UPG messages, plans, command client, upgrade execution, progress and errors | `crc32fast`, `serde_json`, Rust standard library |
| `artinchip-flash` | Public SDK facade, optional USB and UART discovery and adapters, USB interface locking and physical-port reconnect, storage range previews | Core; optional `rusb`, `fs2` and `serialport` |
| `artinchip-flash-app` | Root package with the CLI and egui GUI, shared `FlashJob`, configuration and migration, internationalization, logging and statistics, driver/environment tools, AiBurn compatibility and updates | SDK with both transports, application dependencies |

```mermaid
flowchart TD
    CLI --> Job[Application FlashJob]
    GUI --> Job
    Job --> SDK[artinchip-flash SDK]
    Job --> Vendor[Optional upgcmd pre-erase]
    SDK --> Core[aic-upg-core]
    Core --> Transport[UpgTransport]
    USB[USB adapter] -. implements .-> Transport
    UART[UART adapter] -. implements .-> Transport
    Mock[Mock device] -. implements .-> Transport
```

`FirmwareImage` owns immutable image bytes, the decoded header and the META table. Its `prepare` method checks the CRC of each component and resolves the partition selection into a `PreparedFlash`. The same prepared bytes and options feed the executor. `BurnPlan` retains the existing JSON projection. `UpgDevice<T>` exposes diagnostic and UPG commands over `UpgTransport`. USB implements bulk CBW/CSW operations, interface ownership and physical-port reconnect. UART implements the serial handshake, stop-and-wait frames, CRC16, baud negotiation and reconnect. Both adapters retain their existing transfer policies.

The command client and engine are in `aic-upg-core/src/device`. `commands` sends UPG headers, data and responses. `plan` validates selected components. `engine` checks the boot stage, sends RAM updater components when selected, reconnects and probes the bootloader, sets the upgrade configuration, sends `image.info` and selected storage components, verifies applicable results, ends the upgrade and requests reset when configured. `options` and `events` define cancellation and callbacks. Required transaction failures stop the engine. Existing missing-response policies for commands that can reset the device are exercised separately.

CLI and GUI both prepare a plan before opening a transport. `FlashJob` opens the selected target, handles any explicitly requested vendor pre-erase, then invokes `PreparedFlash::execute`. Pre-erase validates the device's boot stage and reported media, releases the native connection for the vendor tool and reopens the pinned target afterward. The CLI renders text or newline-delimited JSON. The GUI forwards the same events from a worker thread. The SDK itself has no AiBurn dependency.

The core simulator records UPG transactions and injects response failures. Fixed vectors exercise CBW/CSW, UPG headers, META fields and UART frame encoding. The serial adapter also has an in-memory protocol peer. CLI subprocess tests compare text and JSON with the original implementation using synthetic firmware. The external SDK integration test uses a scripted transport that checks the expected transaction sequence, CSW policies and payloads.
