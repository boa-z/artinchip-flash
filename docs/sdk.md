# Rust SDK

Add the SDK with a path to `crates/artinchip-flash` in a checkout. A Git dependency can also select the `artinchip-flash` package at a reviewed commit. The application stays at the workspace root and builds `artinchip-flash` and `artinchip-flash-gui`.

```toml
[dependencies]
artinchip-flash = { path = "/path/to/artinchip-flash/crates/artinchip-flash", default-features = false }
```

```rust
use artinchip_flash::{FirmwareImage, FlashError};

fn plan(path: &std::path::Path) -> Result<(), FlashError> {
    let image = FirmwareImage::open(path)?;
    println!("{} {}", image.summary().product, image.summary().version);
    let mut options = image.default_options();
    options.selected_parts = vec!["os".to_owned()];
    options.partition_upgrade = true;
    let prepared = image.prepare(options)?;
    println!("{}", prepared.plan().to_json());
    Ok(())
}
```

`FirmwareImage::validate` checks the whole image. `prepare` performs those integrity checks while applying a particular partition selection. An alias must identify exactly one target. `BurnOptions::no_updater` selects stage 1, which is the U-Boot upgrade mode. The default expects stage 0, or ROM/BROM. `FlashError` distinguishes image I/O, malformed images, invalid plans, device operations, device CRC mismatches and cancellation. Match it with a wildcard for future variants. The command-level and transport APIs retain their descriptive `String` errors.

Enable `usb` for `AicDevice::scan_selectable_devices` and `AicDevice::open_selector`. Use `DeviceSelector::PhysicalPort` to associate the job with a bus and stable port path. `DeviceSelector::Unique` rejects ambiguous USB discovery. Enable `uart` for `UartDevice::list_ports`, `UartDevice::open_port` and `UartDevice::open_auto`. An explicit serial port is appropriate when several boards are connected. Both features are on by default.

Use `prepared.execute(&mut device, Some(&mut callback))` for a synchronous upgrade over a native device or `UpgDevice::new(custom_transport)`. The callback receives `BurnEvent` values on the executing thread. Set `BurnOptions::cancel` to an `Arc<AtomicBool>` before preparing and set the flag from another thread or the callback. The engine observes cancellation at safe transaction boundaries. It cannot interrupt an in-flight OS call or restore an already written partition. `UpgDevice::get_hwinfo` and other command methods are available to advanced integrations. `UpgTransport` implementations own CBW/CSW transactions and define reconnect, write limits and any baud negotiation.

See [development and software verification](development.md) for the external SDK integration test.
