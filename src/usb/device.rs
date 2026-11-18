use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
#[cfg(target_os = "macos")]
use std::process::Command;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use fs2::FileExt;
use rusb::{DeviceHandle, UsbContext};

use crate::device::UpgDevice;
use crate::log_verbose;
use crate::protocol::cbw_csw::*;
use crate::transport::{CswPolicy, UpgTransport};

const AIC_VID: u16 = 0x33C3;
const AIC_PID: u16 = 0x6677;
const BULK_OUT_EP: u8 = 0x02;
const BULK_IN_EP: u8 = 0x81;
const TIMEOUT_MS: Duration = Duration::from_secs(30);
const SHORT_TIMEOUT: Duration = Duration::from_millis(500);

/// Bulk-transfer ceiling, overridable for fast failure while debugging:
/// `ARTINCHIP_FLASH_TIMEOUT_MS` (milliseconds, floor 500ms, default 30000).
/// Short timeouts only change how long we wait, never the wire bytes.
fn bulk_timeout() -> Duration {
    parse_timeout_ms(std::env::var("ARTINCHIP_FLASH_TIMEOUT_MS").ok().as_deref())
}

/// Pure parser for [`bulk_timeout`] (kept separate so unit tests don't have
/// to mutate the process-global environment).
fn parse_timeout_ms(var: Option<&str>) -> Duration {
    var.and_then(|text| text.trim().parse::<u64>().ok())
        .map(|ms| ms.max(500))
        .map(Duration::from_millis)
        .unwrap_or(TIMEOUT_MS)
}
const BULK_WRITE_CHUNK: usize = 64 * 1024;
const RECONNECT_SETTLE_DELAY: Duration = Duration::from_millis(120);
const START_WRITE_RETRY_DELAY: Duration = Duration::from_millis(100);
const START_WRITE_RETRY_TIMEOUT: Duration = Duration::from_secs(5);

pub use crate::device::{BurnCallback, BurnEvent, BurnOptions};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeviceInfo {
    pub bus_number: u8,
    pub address: u8,
    pub vendor_id: u16,
    pub product_id: u16,
    pub port_path: String,
    pub speed: String,
    pub ready: bool,
    pub status: Option<String>,
}

#[derive(Clone, Debug)]
pub struct UsbDeviceInfo {
    pub bus_number: u8,
    pub address: u8,
    pub vendor_id: u16,
    pub product_id: u16,
    pub port_path: String,
    pub speed: String,
    pub class_code: u8,
    pub subclass_code: u8,
    pub protocol_code: u8,
}

/// How to pick one ArtInChip device when several are attached.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DeviceSelector {
    /// Exactly one device must be present.
    Unique,
    /// Stable physical USB port path, e.g. `9-2`.
    PortPath(String),
    PhysicalPort(u8, String),
    /// Volatile bus:address pair, e.g. `1:45`.
    BusAddress(u8, u8),
}

impl DeviceSelector {
    /// Parse `--device` (`port-path` or `bus:address`); `None` means Unique.
    pub fn parse(selector: Option<&str>) -> Result<Self, String> {
        let Some(text) = selector.map(str::trim).filter(|text| !text.is_empty()) else {
            return Ok(Self::Unique);
        };
        if let Some((bus, address)) = text.split_once(':') {
            let bus = bus
                .parse::<u8>()
                .map_err(|_| format!("Invalid bus number in '{}'", text))?;
            let address = address
                .parse::<u8>()
                .map_err(|_| format!("Invalid address in '{}'", text))?;
            return Ok(Self::BusAddress(bus, address));
        }
        Ok(Self::PortPath(text.to_string()))
    }
}

/// Pick the single candidate matching `selector`.
fn select_candidate(
    selector: &DeviceSelector,
    candidates: &[(u8, u8, String)],
) -> Result<(u8, u8), String> {
    let describe = |candidates: &[(u8, u8, String)]| {
        candidates
            .iter()
            .map(|(bus, address, path)| {
                format!(
                    "bus {} address {} path {}",
                    bus,
                    address,
                    if path.is_empty() { "?" } else { path }
                )
            })
            .collect::<Vec<_>>()
            .join("; ")
    };

    match selector {
        DeviceSelector::Unique => match candidates {
            [] => Err("No ArtInChip device found (VID=0x33C3, PID=0x6677)".to_string()),
            [one] => Ok((one.0, one.1)),
            many => Err(format!(
                "Multiple ArtInChip devices found; pass --device <port-path|bus:address>: {}",
                describe(many)
            )),
        },
        DeviceSelector::PortPath(path) | DeviceSelector::PhysicalPort(_, path) => {
            let found: Vec<_> = candidates
                .iter()
                .filter(|(bus, _, candidate_path)| {
                    !path.is_empty()
                        && candidate_path == path
                        && !matches!(selector, DeviceSelector::PhysicalPort(wanted, _) if wanted != bus)
                })
                .collect();
            match found.as_slice() {
                [one] => Ok((one.0, one.1)),
                [] => Err(format!("No ArtInChip device at port path '{}'", path)),
                _ => Err(format!(
                    "Multiple ArtInChip devices at port path '{}'",
                    path
                )),
            }
        }
        DeviceSelector::BusAddress(bus, address) => {
            let found: Vec<_> = candidates
                .iter()
                .filter(|(candidate_bus, candidate_address, _)| {
                    candidate_bus == bus && candidate_address == address
                })
                .collect();
            match found.as_slice() {
                [one] => Ok((one.0, one.1)),
                [] => Err(format!(
                    "No ArtInChip device at bus {} address {}",
                    bus, address
                )),
                _ => Err(format!(
                    "Multiple ArtInChip devices at bus {} address {}",
                    bus, address
                )),
            }
        }
    }
}

/// USB transport for the ArtInChip UPG protocol (CBW/CSW over bulk endpoints).
pub struct UsbTransport {
    handle: DeviceHandle<rusb::Context>,
    _access_lock: UsbAccessLock,
    tag: u32,
    in_buf: Vec<u8>,
    bus_number: u8,
    address: u8,
    /// Stable physical USB port path (e.g. "9-2") used to re-find the
    /// device after the updater re-enumerates it.
    port_path: String,
}

/// Backwards compatible alias: the USB bound device.
pub type AicDevice = UpgDevice<UsbTransport>;

impl UpgDevice<UsbTransport> {
    pub fn list_usb_devices() -> Result<Vec<UsbDeviceInfo>, String> {
        let context = rusb::Context::new().map_err(|e| format!("Failed to init USB: {}", e))?;
        let devices = context
            .devices()
            .map_err(|e| format!("Failed to list USB devices: {}", e))?;

        let mut found = Vec::new();
        for device in devices.iter() {
            let desc = device
                .device_descriptor()
                .map_err(|e| format!("Failed to get device descriptor: {}", e))?;
            let port_path = device
                .port_numbers()
                .map(|ports| {
                    ports
                        .iter()
                        .map(u8::to_string)
                        .collect::<Vec<_>>()
                        .join("-")
                })
                .unwrap_or_default();
            found.push(UsbDeviceInfo {
                bus_number: device.bus_number(),
                address: device.address(),
                vendor_id: desc.vendor_id(),
                product_id: desc.product_id(),
                port_path,
                speed: format!("{:?}", device.speed()),
                class_code: desc.class_code(),
                subclass_code: desc.sub_class_code(),
                protocol_code: desc.protocol_code(),
            });
        }
        Ok(found)
    }

    pub fn scan_devices() -> Result<Vec<DeviceInfo>, String> {
        #[cfg(target_os = "macos")]
        {
            if let Ok(devices) = scan_devices_macos_ioreg() {
                return Ok(devices);
            }
        }
        scan_devices_libusb()
    }

    pub fn scan_devices_libusb() -> Result<Vec<DeviceInfo>, String> {
        scan_devices_libusb()
    }

    pub fn scan_selectable_devices() -> Result<Vec<DeviceInfo>, String> {
        let devices = scan_devices_libusb()?;
        #[cfg(target_os = "macos")]
        if let Ok(statuses) = scan_devices_macos_ioreg() {
            let mut devices = devices;
            for device in &mut devices {
                if let Some(status) = statuses.iter().find(|status| {
                    !status.ready && status.address != 0 && status.address == device.address
                }) {
                    device.ready = false;
                    device.status.clone_from(&status.status);
                }
            }
            return Ok(devices);
        }
        Ok(devices)
    }

    pub fn scan_devices_fast() -> Result<Vec<DeviceInfo>, String> {
        #[cfg(target_os = "macos")]
        {
            scan_devices_macos_ioreg()
        }
        #[cfg(not(target_os = "macos"))]
        {
            scan_devices_libusb()
        }
    }

    pub fn open_first() -> Result<Self, String> {
        Self::open_selector(DeviceSelector::Unique)
    }

    pub fn open_by_location(bus_number: u8, address: u8) -> Result<Self, String> {
        Self::open_selector(DeviceSelector::BusAddress(bus_number, address))
    }

    pub fn open_by_port_path(path: &str) -> Result<Self, String> {
        Self::open_selector(DeviceSelector::PortPath(path.to_string()))
    }

    /// Open the requested device; `None` requires exactly one candidate.
    pub fn open_selected(selector: Option<&str>) -> Result<Self, String> {
        Self::open_selector(DeviceSelector::parse(selector)?)
    }

    pub fn open_selector(selector: DeviceSelector) -> Result<Self, String> {
        Self::open_matching_with_recovery(selector, false)
    }

    fn open_matching_with_recovery(
        selector: DeviceSelector,
        recover_endpoints: bool,
    ) -> Result<Self, String> {
        let access_lock = UsbAccessLock::try_acquire()?;
        Self::open_matching_with_lock(selector, recover_endpoints, access_lock)
    }

    fn open_matching_with_lock(
        selector: DeviceSelector,
        recover_endpoints: bool,
        access_lock: UsbAccessLock,
    ) -> Result<Self, String> {
        let transport =
            UsbTransport::open_matching_with_lock(selector, recover_endpoints, access_lock)?;
        Ok(Self::new(transport))
    }
}

impl UsbTransport {
    fn open_matching_with_lock(
        selector: DeviceSelector,
        recover_endpoints: bool,
        access_lock: UsbAccessLock,
    ) -> Result<Self, String> {
        #[cfg(target_os = "macos")]
        if let Some(err) = macos_preflight_open_error(None) {
            return Err(err);
        }

        let context = rusb::Context::new().map_err(|e| format!("Failed to init USB: {}", e))?;
        let devices = context
            .devices()
            .map_err(|e| format!("Failed to list USB devices: {}", e))?;

        let mut candidates: Vec<(u8, u8, String)> = Vec::new();
        for device in devices.iter() {
            let desc = device
                .device_descriptor()
                .map_err(|e| format!("Failed to get device descriptor: {}", e))?;
            if desc.vendor_id() == AIC_VID && desc.product_id() == AIC_PID {
                let port_path = device
                    .port_numbers()
                    .map(|ports| {
                        ports
                            .iter()
                            .map(u8::to_string)
                            .collect::<Vec<_>>()
                            .join("-")
                    })
                    .unwrap_or_default();
                candidates.push((device.bus_number(), device.address(), port_path));
            }
        }
        let wanted = select_candidate(&selector, &candidates)?;
        log_verbose!(
            "Selected ArtInChip device at bus {} address {} ({} candidate(s))",
            wanted.0,
            wanted.1,
            candidates.len()
        );

        for device in devices.iter() {
            let desc = device
                .device_descriptor()
                .map_err(|e| format!("Failed to get device descriptor: {}", e))?;
            if desc.vendor_id() != AIC_VID || desc.product_id() != AIC_PID {
                continue;
            }
            if (device.bus_number(), device.address()) != wanted {
                continue;
            }
            #[cfg(target_os = "macos")]
            if let Err(e) = macos_check_device_ready(device.address()) {
                return Err(format!(
                    "Found ArtInChip device at bus {} address {}, but macOS has not configured it for USB transfers: {}",
                    device.bus_number(),
                    device.address(),
                    e
                ));
            }
            let handle = device.open().map_err(|e| {
                format!(
                    "Found ArtInChip device at bus {} address {}, but failed to open it: {}",
                    device.bus_number(),
                    device.address(),
                    format_usb_open_error(e, device.address())
                )
            })?;
            if let Ok(active) = handle.kernel_driver_active(0) {
                if active {
                    let _ = handle.detach_kernel_driver(0);
                }
            }
            if let Ok(desc) = device.config_descriptor(0) {
                for iface in desc.interfaces() {
                    for desc in iface.descriptors() {
                        log_verbose!(
                            "  Interface {}: {} endpoints",
                            desc.interface_number(),
                            desc.num_endpoints()
                        );
                        for ep in desc.endpoint_descriptors() {
                            log_verbose!(
                                "    EP 0x{:02x} {} max_packet={}",
                                ep.address(),
                                if ep.direction() == rusb::Direction::In {
                                    "IN"
                                } else {
                                    "OUT"
                                },
                                ep.max_packet_size()
                            );
                        }
                    }
                }
            }

            handle
                .claim_interface(0)
                .map_err(|e| format!("Failed to claim interface: {}", e))?;

            let port_path = device
                .port_numbers()
                .map(|ports| {
                    ports
                        .iter()
                        .map(u8::to_string)
                        .collect::<Vec<_>>()
                        .join("-")
                })
                .unwrap_or_default();
            let mut transport = Self {
                handle,
                _access_lock: access_lock,
                tag: 1,
                in_buf: Vec::new(),
                bus_number: device.bus_number(),
                address: device.address(),
                port_path,
            };
            if recover_endpoints {
                let _ = transport.handle.clear_halt(BULK_OUT_EP);
                let _ = transport.handle.clear_halt(BULK_IN_EP);
                log_verbose!(
                    "  Cleared halt on EP 0x{:02x} and 0x{:02x}",
                    BULK_OUT_EP,
                    BULK_IN_EP
                );
                transport.drain_in_endpoint(Duration::from_millis(50), 64 * 1024)?;
            }
            return Ok(transport);
        }
        Err(format!(
            "ArtInChip device disappeared before it could be opened (bus {} address {})",
            wanted.0, wanted.1
        ))
    }

    fn reopen(&mut self) -> Result<(), String> {
        // Re-select by the stable physical port path.  Never fall back to
        // "first device": that could silently burn a different board.
        if self.port_path.is_empty() {
            return Err("Cannot reconnect safely without a physical USB port path".to_string());
        }
        let selector = DeviceSelector::PhysicalPort(self.bus_number, self.port_path.clone());
        let replacement =
            UsbTransport::open_matching_with_lock(selector, false, self._access_lock.clone())?;
        if !self.port_path.is_empty() && replacement.port_path != self.port_path {
            return Err(format!(
                "Device reconnected on a different port path: {} -> {}",
                self.port_path, replacement.port_path
            ));
        }
        *self = replacement;
        Ok(())
    }

    fn has_device_at(bus_number: u8, address: u8) -> Result<bool, String> {
        let context = rusb::Context::new().map_err(|e| format!("Failed to init USB: {}", e))?;
        let devices = context
            .devices()
            .map_err(|e| format!("Failed to list USB devices: {}", e))?;

        for device in devices.iter() {
            let desc = device
                .device_descriptor()
                .map_err(|e| format!("Failed to get device descriptor: {}", e))?;
            if desc.vendor_id() == AIC_VID
                && desc.product_id() == AIC_PID
                && device.bus_number() == bus_number
                && device.address() == address
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn wait_reconnect(&mut self, timeout: Duration) -> Result<(), String> {
        log_verbose!("Waiting for ArtInChip device to reconnect...");
        let old_bus = self.bus_number;
        let old_address = self.address;
        let deadline = Instant::now() + timeout;
        let mut last_err = String::new();
        let mut old_device_gone = false;
        while Instant::now() < deadline {
            if !old_device_gone {
                match Self::has_device_at(old_bus, old_address) {
                    Ok(false) => {
                        old_device_gone = true;
                        log_verbose!("  Previous device {}:{} disappeared", old_bus, old_address);
                    }
                    Ok(true) => {
                        thread::sleep(Duration::from_millis(100));
                        continue;
                    }
                    Err(e) => last_err = e,
                }
            }

            if old_device_gone {
                match self.reopen() {
                    Ok(()) => {
                        log_verbose!(
                            "Device reconnected at {}:{}.",
                            self.bus_number,
                            self.address
                        );
                        thread::sleep(RECONNECT_SETTLE_DELAY);
                        return Ok(());
                    }
                    Err(e) => last_err = e,
                }
            }
            thread::sleep(Duration::from_millis(100));
        }
        Err(format!(
            "Timed out waiting for device reconnect: {}",
            last_err
        ))
    }

    fn drain_in_endpoint(&mut self, timeout: Duration, max_bytes: usize) -> Result<(), String> {
        let mut total = 0usize;
        let mut buf = [0u8; 512];
        loop {
            match self.handle.read_bulk(BULK_IN_EP, &mut buf, timeout) {
                Ok(n) => {
                    if n == 0 {
                        break;
                    }
                    total += n;
                    log_verbose!("  Flushed {} stale bytes from IN EP", n);
                    if total >= max_bytes {
                        log_verbose!("  Stopped IN flush after {} bytes", total);
                        break;
                    }
                }
                Err(rusb::Error::Timeout) => break,
                Err(e) => return Err(format!("IN EP flush error: {}", e)),
            }
        }
        Ok(())
    }

    fn next_tag(&mut self) -> u32 {
        let tag = self.tag;
        self.tag = self.tag.wrapping_add(1).max(1);
        tag
    }

    // ── Low-level transactions ─────────────────────────────────────────

    fn write_txn_inner(
        &mut self,
        payload: &[u8],
        policy: CswPolicy,
    ) -> Result<Option<AicCsw>, String> {
        let tag = self.next_tag();

        let cbw = AicCbw::new_write(tag, payload.len() as u32);
        let cbw_bytes = cbw.to_bytes();
        log_verbose!(
            "  >> WRITE CBW tag={} len={} cbw={:02x?}",
            tag,
            payload.len(),
            cbw_bytes
        );
        self.write_bulk(cbw_bytes)?;
        if !payload.is_empty() {
            log_verbose!("  >> DATA len={}", payload.len());
            self.write_bulk_data_phase(payload)?;
        }
        let csw = self.read_csw(tag, policy)?;
        if let Some(csw) = &csw {
            log_verbose!(
                "  << CSW tag={} status={} residue={} sig=0x{:08x}",
                csw.tag_val(),
                csw.status_val(),
                csw.data_residue_val(),
                csw.signature()
            );
            self.check_csw(csw, tag)?;
        }
        Ok(csw)
    }

    fn read_txn_inner(&mut self, read_len: u32, policy: CswPolicy) -> Result<Vec<u8>, String> {
        let tag = self.next_tag();

        let cbw = AicCbw::new_read(tag, read_len);
        log_verbose!(
            "  >> READ CBW tag={} len={} cbw={:02x?}",
            tag,
            read_len,
            cbw.to_bytes()
        );
        self.write_bulk(cbw.to_bytes())?;

        let data = self.read_exact_from_in(read_len as usize, bulk_timeout())?;
        log_verbose!("  << DATA {} bytes", data.len());

        let csw = self.read_csw(tag, policy)?;
        if let Some(csw) = &csw {
            log_verbose!(
                "  << CSW tag={} status={} residue={} sig=0x{:08x}",
                csw.tag_val(),
                csw.status_val(),
                csw.data_residue_val(),
                csw.signature()
            );
            self.check_csw(csw, tag)?;
        } else if policy == CswPolicy::Required {
            return Err("CSW unexpectedly missing".to_string());
        }
        Ok(data)
    }

    fn write_bulk(&self, data: &[u8]) -> Result<(), String> {
        self.write_bulk_with_timeout(data, bulk_timeout())
    }

    fn write_bulk_with_timeout(&self, data: &[u8], timeout: Duration) -> Result<(), String> {
        let mut written = 0usize;
        while written < data.len() {
            let end = (written + BULK_WRITE_CHUNK).min(data.len());
            let n = self
                .handle
                .write_bulk(BULK_OUT_EP, &data[written..end], timeout)
                .map_err(|e| format!("Bulk write failed at {}/{}: {}", written, data.len(), e))?;
            if n == 0 {
                return Err("Bulk write made no progress".to_string());
            }
            written += n;
        }
        Ok(())
    }

    fn write_bulk_data_phase(&self, payload: &[u8]) -> Result<(), String> {
        let deadline = Instant::now() + START_WRITE_RETRY_TIMEOUT;
        let mut attempts = 0usize;
        loop {
            match self.write_bulk_with_timeout(payload, Duration::from_secs(1)) {
                Ok(()) => return Ok(()),
                Err(e)
                    if is_bulk_write_start_timeout(&e, payload.len())
                        && Instant::now() < deadline =>
                {
                    attempts += 1;
                    log_verbose!(
                        "  >> DATA start retry #{} after endpoint settle: {}",
                        attempts,
                        e
                    );
                    thread::sleep(START_WRITE_RETRY_DELAY);
                }
                Err(e) => return Err(e),
            }
        }
    }

    fn read_bulk_to_buffer(&mut self, timeout: Duration) -> Result<usize, rusb::Error> {
        let mut buf = [0u8; 64 * 1024];
        let n = self.handle.read_bulk(BULK_IN_EP, &mut buf, timeout)?;
        if n > 0 {
            log_verbose!("  << IN EP raw {} bytes: {:02x?}", n, &buf[..n.min(128)]);
            self.in_buf.extend_from_slice(&buf[..n]);
        }
        Ok(n)
    }

    fn read_exact_from_in(&mut self, len: usize, timeout: Duration) -> Result<Vec<u8>, String> {
        let deadline = Instant::now() + timeout;
        while self.in_buf.len() < len {
            let now = Instant::now();
            if now >= deadline {
                if let Some(err) = self.unexpected_csw_error("Bulk read timed out") {
                    return Err(err);
                }
                return Err(format!(
                    "Bulk read timed out with {}/{} bytes buffered",
                    self.in_buf.len(),
                    len
                ));
            }
            let remaining = deadline.saturating_duration_since(now);
            match self.read_bulk_to_buffer(remaining.min(bulk_timeout())) {
                Ok(0) => {}
                Ok(n) => log_verbose!(
                    "  << DATA buffered {} bytes (buffer={}/{})",
                    n,
                    self.in_buf.len(),
                    len
                ),
                Err(rusb::Error::Timeout) => {
                    if let Some(err) = self.unexpected_csw_error("Bulk read timed out") {
                        return Err(err);
                    }
                    return Err(format!(
                        "Bulk read timed out with {}/{} bytes buffered",
                        self.in_buf.len(),
                        len
                    ));
                }
                Err(e) => return Err(format!("Bulk read failed: {}", e)),
            }
        }
        Ok(self.in_buf.drain(..len).collect())
    }

    fn unexpected_csw_error(&self, context: &str) -> Option<String> {
        if self.in_buf.len() < 13 || self.find_csw_signature() != Some(0) {
            return None;
        }
        let csw = AicCsw::from_bytes(&self.in_buf[..13])?;
        Some(format!(
            "{}: device returned CSW instead of DATA (tag={}, status={}, residue={}, buffered={})",
            context,
            csw.tag_val(),
            csw.status_val(),
            csw.data_residue_val(),
            self.in_buf.len()
        ))
    }

    fn find_csw_signature(&self) -> Option<usize> {
        let sig = AIC_USB_SIGN_USBS.to_le_bytes();
        self.in_buf.windows(4).position(|w| w == sig)
    }

    fn read_csw(&mut self, expected_tag: u32, policy: CswPolicy) -> Result<Option<AicCsw>, String> {
        let deadline = Instant::now()
            + if policy == CswPolicy::AllowMissing {
                SHORT_TIMEOUT
            } else {
                bulk_timeout()
            };
        loop {
            if let Some(pos) = self.find_csw_signature() {
                if pos > 0 {
                    log_verbose!("  << Dropping {} non-CSW stale bytes before USBS", pos);
                    self.in_buf.drain(..pos);
                }
                if self.in_buf.len() < 13 {
                    if let Err(e) = self.fill_until(deadline, 13) {
                        if policy == CswPolicy::AllowMissing {
                            log_verbose!(
                                "  << Incomplete CSW accepted by transaction policy: {}",
                                e
                            );
                            self.in_buf.clear();
                            return Ok(None);
                        }
                        return Err(e);
                    }
                    continue;
                }
                let csw = AicCsw::from_bytes(&self.in_buf[..13])
                    .ok_or_else(|| "Failed to parse CSW".to_string())?;
                log_verbose!(
                    "  << CSW candidate sig=0x{:08x} tag={} status={} residue={}",
                    csw.signature(),
                    csw.tag_val(),
                    csw.status_val(),
                    csw.data_residue_val()
                );
                self.in_buf.drain(..13);

                if csw.tag_val() == expected_tag {
                    return Ok(Some(csw));
                }

                log_verbose!(
                    "  << Discarding stale CSW tag={} while expecting tag={}",
                    csw.tag_val(),
                    expected_tag
                );
                continue;
            }

            if !self.in_buf.is_empty() && self.in_buf.len() > 3 {
                let keep = self.in_buf.split_off(self.in_buf.len() - 3);
                let dropped = std::mem::replace(&mut self.in_buf, keep).len();
                log_verbose!("  << Dropping {} bytes without CSW signature", dropped);
            }

            let now = Instant::now();
            if now >= deadline {
                if policy == CswPolicy::AllowMissing {
                    log_verbose!("  << No CSW before timeout; accepted by transaction policy");
                    return Ok(None);
                }
                return Err(format!("No CSW for tag {} before timeout", expected_tag));
            }
            match self
                .read_bulk_to_buffer(deadline.saturating_duration_since(now).min(SHORT_TIMEOUT))
            {
                Ok(_) => {}
                Err(rusb::Error::Timeout) if policy == CswPolicy::AllowMissing => {
                    log_verbose!("  << No CSW after short timeout; accepted by transaction policy");
                    return Ok(None);
                }
                Err(rusb::Error::Pipe | rusb::Error::NoDevice)
                    if policy == CswPolicy::AllowMissing =>
                {
                    log_verbose!(
                        "  << Device disconnected before CSW; accepted by transaction policy"
                    );
                    return Ok(None);
                }
                Err(rusb::Error::Timeout) => {}
                Err(e) => return Err(format!("IN EP read failed: {}", e)),
            }
        }
    }

    fn fill_until(&mut self, deadline: Instant, min_len: usize) -> Result<(), String> {
        while self.in_buf.len() < min_len {
            let now = Instant::now();
            if now >= deadline {
                return Err(format!(
                    "Timed out waiting for {} buffered bytes (have {})",
                    min_len,
                    self.in_buf.len()
                ));
            }
            match self
                .read_bulk_to_buffer(deadline.saturating_duration_since(now).min(SHORT_TIMEOUT))
            {
                Ok(_) => {}
                Err(rusb::Error::Timeout) => {}
                Err(e) => return Err(format!("IN EP read failed: {}", e)),
            }
        }
        Ok(())
    }

    fn check_csw(&self, csw: &AicCsw, expected_tag: u32) -> Result<(), String> {
        if csw.tag_val() != expected_tag {
            return Err(format!(
                "CSW tag mismatch: got {}, expected {}",
                csw.tag_val(),
                expected_tag
            ));
        }
        if !csw.is_ok() {
            return Err(format!(
                "CSW failed: status={} residue={}",
                csw.status_val(),
                csw.data_residue_val()
            ));
        }
        Ok(())
    }
}

impl UpgTransport for UsbTransport {
    fn write_txn(&mut self, payload: &[u8], policy: CswPolicy) -> Result<Option<AicCsw>, String> {
        match self.write_txn_inner(payload, policy) {
            Ok(csw) => Ok(csw),
            Err(e) if e.contains("Bulk write failed at 0/31") || e.contains("Pipe") => {
                log_verbose!("  >> WRITE retry after reconnect: {}", e);
                self.wait_reconnect(Duration::from_secs(10))?;
                self.write_txn_inner(payload, policy)
            }
            Err(e) => Err(e),
        }
    }

    fn read_txn(&mut self, read_len: u32, policy: CswPolicy) -> Result<Vec<u8>, String> {
        self.read_txn_inner(read_len, policy)
    }

    fn reconnect(&mut self, timeout: Duration) -> Result<(), String> {
        self.wait_reconnect(timeout)
    }

    fn drain_rx(&mut self, timeout: Duration, max_bytes: usize) -> Result<(), String> {
        self.drain_in_endpoint(timeout, max_bytes)
    }

    fn transport_name(&self) -> &'static str {
        "USB"
    }

    fn max_write_chunk(&self, _block_size: u32) -> usize {
        BULK_WRITE_CHUNK
    }
}

impl Drop for UsbTransport {
    fn drop(&mut self) {
        let _ = self.handle.release_interface(0);
    }
}

fn is_bulk_write_start_timeout(err: &str, len: usize) -> bool {
    err.contains(&format!(
        "Bulk write failed at 0/{}: Operation timed out",
        len
    ))
}

fn scan_devices_libusb() -> Result<Vec<DeviceInfo>, String> {
    let context = rusb::Context::new().map_err(|e| format!("Failed to init USB: {}", e))?;
    let devices = context
        .devices()
        .map_err(|e| format!("Failed to list USB devices: {}", e))?;

    let mut found = Vec::new();
    for device in devices.iter() {
        let desc = device
            .device_descriptor()
            .map_err(|e| format!("Failed to get device descriptor: {}", e))?;
        if desc.vendor_id() != AIC_VID || desc.product_id() != AIC_PID {
            continue;
        }
        let port_path = device
            .port_numbers()
            .map(|ports| {
                ports
                    .iter()
                    .map(u8::to_string)
                    .collect::<Vec<_>>()
                    .join("-")
            })
            .unwrap_or_default();
        found.push(DeviceInfo {
            bus_number: device.bus_number(),
            address: device.address(),
            vendor_id: desc.vendor_id(),
            product_id: desc.product_id(),
            port_path,
            speed: format!("{:?}", device.speed()),
            ready: true,
            status: None,
        });
    }
    Ok(found)
}

#[cfg(target_os = "macos")]
fn scan_devices_macos_ioreg() -> Result<Vec<DeviceInfo>, String> {
    let output = Command::new("ioreg")
        .args(["-r", "-c", "IOUSBHostDevice", "-l", "-w", "0", "-d", "2"])
        .output()
        .map_err(|e| format!("Failed to run ioreg: {}", e))?;
    if !output.status.success() {
        return Err(format!("ioreg exited with {}", output.status));
    }
    let text = String::from_utf8(output.stdout)
        .map_err(|e| format!("ioreg output is not UTF-8: {}", e))?;

    let mut found = Vec::new();
    let mut current: Option<(IoregUsbDevice, String)> = None;
    for line in text.lines() {
        if line.contains("<class IOUSBHostDevice") {
            if let Some((device, _)) = current.take() {
                push_ioreg_device(&mut found, Some(device));
            }
            current = Some((
                IoregUsbDevice::default(),
                ioreg_device_property_prefix(line),
            ));
            continue;
        }
        let Some((device, property_prefix)) = current.as_mut() else {
            continue;
        };
        if line.contains("<class IOUSBHostInterface") {
            device.has_interface = true;
            continue;
        }
        if line == format!("{} }}", property_prefix) {
            if let Some((device, _)) = current.take() {
                push_ioreg_device(&mut found, Some(device));
            }
            continue;
        }
        if !line.starts_with(property_prefix.as_str()) {
            continue;
        }

        if let Some(value) = parse_ioreg_number(line, "idVendor") {
            device.vendor_id = Some(value as u16);
        } else if let Some(value) = parse_ioreg_number(line, "idProduct") {
            device.product_id = Some(value as u16);
        } else if parse_ioreg_number(line, "kUSBCurrentConfiguration").is_some() {
            device.configured = true;
        } else if let Some(value) = parse_ioreg_number(line, "kUSBAddress")
            .or_else(|| parse_ioreg_number(line, "USB Address"))
        {
            device.address = Some(value as u8);
        } else if let Some(value) = parse_ioreg_number(line, "locationID") {
            device.location_id = Some(value as u32);
        } else if let Some(value) = parse_ioreg_number(line, "USBSpeed") {
            device.usb_speed = Some(value as u8);
        }
    }
    if let Some((device, _)) = current {
        push_ioreg_device(&mut found, Some(device));
    }
    Ok(found)
}

#[cfg(target_os = "macos")]
#[derive(Default)]
struct IoregUsbDevice {
    vendor_id: Option<u16>,
    product_id: Option<u16>,
    address: Option<u8>,
    location_id: Option<u32>,
    usb_speed: Option<u8>,
    configured: bool,
    has_interface: bool,
}

#[cfg(target_os = "macos")]
fn push_ioreg_device(found: &mut Vec<DeviceInfo>, device: Option<IoregUsbDevice>) {
    let Some(device) = device else {
        return;
    };
    if device.vendor_id != Some(AIC_VID) || device.product_id != Some(AIC_PID) {
        return;
    }
    let status = macos_not_ready_status(device.configured, device.has_interface);
    found.push(DeviceInfo {
        bus_number: 0,
        address: device.address.unwrap_or(0),
        vendor_id: AIC_VID,
        product_id: AIC_PID,
        port_path: device
            .location_id
            .map(location_id_to_port_path)
            .unwrap_or_default(),
        speed: device
            .usb_speed
            .map(usb_speed_label)
            .unwrap_or("Unknown")
            .to_string(),
        ready: status.is_none(),
        status,
    });
}

#[cfg(target_os = "macos")]
fn ioreg_device_property_prefix(device_line: &str) -> String {
    let indent = device_line.split("+-o ").next().unwrap_or_default();
    format!("{}  |", indent)
}

#[cfg(target_os = "macos")]
fn parse_ioreg_number(line: &str, key: &str) -> Option<u64> {
    let pattern = format!("\"{}\" = ", key);
    let value = line.split_once(&pattern)?.1.trim();
    value
        .split(|ch: char| !ch.is_ascii_hexdigit() && ch != 'x' && ch != 'X')
        .next()
        .and_then(|raw| {
            if let Some(hex) = raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X")) {
                u64::from_str_radix(hex, 16).ok()
            } else {
                raw.parse().ok()
            }
        })
}

#[cfg(target_os = "macos")]
fn location_id_to_port_path(location_id: u32) -> String {
    let path = location_id >> 16;
    let text = format!("{:04x}", path);
    let ports = text.trim_start_matches('0');
    if ports.is_empty() {
        String::new()
    } else {
        ports
            .chars()
            .map(|ch| ch.to_string())
            .collect::<Vec<_>>()
            .join("-")
    }
}

#[cfg(target_os = "macos")]
fn usb_speed_label(speed: u8) -> &'static str {
    match speed {
        1 => "Low/Full",
        2 => "Full",
        3 => "High",
        4 => "Super",
        _ => "Unknown",
    }
}

#[cfg(target_os = "macos")]
fn macos_preflight_open_error(location: Option<(u8, u8)>) -> Option<String> {
    let devices = scan_devices_macos_ioreg().ok()?;
    let matching = devices
        .iter()
        .filter(|device| {
            location
                .map(|(bus, address)| device.bus_number == bus && device.address == address)
                .unwrap_or(true)
        })
        .collect::<Vec<_>>();
    if matching.is_empty() || matching.iter().any(|device| device.ready) {
        return None;
    }
    matching.first().map(|device| {
        format!(
            "Found ArtInChip device at bus {} address {}, but macOS has not configured it for USB transfers: {}",
            device.bus_number,
            device.address,
            device.status.as_deref().unwrap_or("not ready")
        )
    })
}

#[cfg(target_os = "macos")]
fn macos_check_device_ready(address: u8) -> Result<(), String> {
    let output = Command::new("ioreg")
        .args(["-r", "-c", "IOUSBHostDevice", "-l", "-w", "0", "-d", "2"])
        .output()
        .map_err(|e| format!("failed to inspect IOKit USB state: {}", e))?;
    if !output.status.success() {
        return Err(format!("ioreg exited with {}", output.status));
    }
    let text = String::from_utf8(output.stdout)
        .map_err(|e| format!("ioreg output is not UTF-8: {}", e))?;

    let Some(block) = find_macos_aic_device_block(&text, address) else {
        return Ok(());
    };
    if let Some(status) = macos_not_ready_status(
        block.contains("\"kUSBCurrentConfiguration\" = "),
        block.contains("<class IOUSBHostInterface"),
    ) {
        return Err(status);
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn macos_not_ready_status(configured: bool, has_interface: bool) -> Option<String> {
    if configured && has_interface {
        return None;
    }

    let mut reasons = Vec::new();
    if !configured {
        reasons.push("missing kUSBCurrentConfiguration");
    }
    if !has_interface {
        reasons.push("no IOUSBHostInterface endpoints");
    }
    Some(format!(
        "{}. Reconnect the board in upgrade mode, preferably directly to the Mac without a hub; if it persists, power-cycle the board or reboot macOS.",
        reasons.join(", ")
    ))
}

#[cfg(target_os = "macos")]
fn find_macos_aic_device_block(text: &str, address: u8) -> Option<String> {
    let mut current = String::new();
    for line in text.lines() {
        if line.starts_with("+-o ") && line.contains("<class IOUSBHostDevice") {
            if macos_block_matches_aic(&current, address) {
                return Some(current);
            }
            current.clear();
        }
        if !current.is_empty() || line.starts_with("+-o ") {
            current.push_str(line);
            current.push('\n');
        }
    }
    if macos_block_matches_aic(&current, address) {
        Some(current)
    } else {
        None
    }
}

#[cfg(target_os = "macos")]
fn macos_block_matches_aic(block: &str, address: u8) -> bool {
    block.contains("\"idVendor\" = 13251")
        && block.contains("\"idProduct\" = 26231")
        && (block.contains(&format!("\"kUSBAddress\" = {}", address))
            || block.contains(&format!("\"USB Address\" = {}", address)))
}

#[derive(Clone)]
struct UsbAccessLock {
    _file: Arc<File>,
}

impl UsbAccessLock {
    fn try_acquire() -> Result<Self, String> {
        let path = usb_access_lock_path()?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|e| format!("Failed to open USB access lock '{}': {}", path.display(), e))?;

        match file.try_lock_exclusive() {
            Ok(()) => {
                let _ = file.set_len(0);
                let mut file_for_pid = file
                    .try_clone()
                    .map_err(|e| format!("Failed to clone USB access lock: {}", e))?;
                let _ = writeln!(file_for_pid, "pid={}", std::process::id());
                Ok(Self {
                    _file: Arc::new(file),
                })
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Err(format!(
                "Another artinchip-flash instance is using the ArtInChip USB device{} Close the other CLI/GUI instance and retry. Lock: {}",
                lock_owner_hint(&path),
                path.display()
            )),
            Err(e) => Err(format!(
                "Failed to lock ArtInChip USB access '{}': {}",
                path.display(),
                e
            )),
        }
    }
}

fn lock_owner_hint(path: &std::path::Path) -> String {
    match std::fs::read_to_string(path) {
        Ok(owner) if !owner.trim().is_empty() => format!(" ({}).", owner.trim()),
        _ => ".".to_string(),
    }
}

fn usb_access_lock_path() -> Result<PathBuf, String> {
    let dir = platform_config_dir();
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("Failed to create '{}': {}", dir.display(), e))?;
    Ok(dir.join("artinchip-flash-usb-33c3-6677.lock"))
}

fn platform_config_dir() -> PathBuf {
    crate::standalone::default_app_dir()
}

fn format_usb_open_error(err: rusb::Error, _address: u8) -> String {
    #[cfg(target_os = "macos")]
    {
        if err == rusb::Error::Other {
            let state = macos_check_device_ready(_address)
                .err()
                .map(|reason| format!("; IOKit state: {}", reason))
                .unwrap_or_default();
            return format!(
                "Other error (macOS IOKit refused USBDeviceOpen{}; close other artinchip-flash/AiBurn instances, then unplug and reconnect the board)",
                state
            );
        }
    }
    format!("{}", err)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeout_override_parses_and_floors() {
        assert_eq!(parse_timeout_ms(None), TIMEOUT_MS);
        assert_eq!(parse_timeout_ms(Some("5000")), Duration::from_millis(5000));
        assert_eq!(
            parse_timeout_ms(Some(" 2000 ")),
            Duration::from_millis(2000)
        );
        // Floor, garbage and empty fall back (never fail the transfer path).
        assert_eq!(parse_timeout_ms(Some("0")), Duration::from_millis(500));
        assert_eq!(parse_timeout_ms(Some("100")), Duration::from_millis(500));
        assert_eq!(parse_timeout_ms(Some("nope")), TIMEOUT_MS);
        assert_eq!(parse_timeout_ms(Some("")), TIMEOUT_MS);
    }

    #[test]
    fn selector_parses_port_path_and_bus_address() {
        assert_eq!(DeviceSelector::parse(None).unwrap(), DeviceSelector::Unique);
        assert_eq!(
            DeviceSelector::parse(Some("  ")).unwrap(),
            DeviceSelector::Unique
        );
        assert_eq!(
            DeviceSelector::parse(Some("9-2")).unwrap(),
            DeviceSelector::PortPath("9-2".to_string())
        );
        assert_eq!(
            DeviceSelector::parse(Some("1:45")).unwrap(),
            DeviceSelector::BusAddress(1, 45)
        );
        assert!(DeviceSelector::parse(Some("1:999")).is_err());
        assert!(DeviceSelector::parse(Some("x:y")).is_err());
    }

    #[test]
    fn unique_selector_rejects_multiple_candidates() {
        let candidates = vec![(1, 10, "9-2".to_string()), (1, 11, "9-3".to_string())];
        let err = select_candidate(&DeviceSelector::Unique, &candidates).unwrap_err();
        assert!(err.contains("Multiple ArtInChip devices"), "{}", err);
        assert!(err.contains("9-2"), "{}", err);

        let one = vec![(1, 10, "9-2".to_string())];
        assert_eq!(
            select_candidate(&DeviceSelector::Unique, &one).unwrap(),
            (1, 10)
        );
    }

    #[test]
    fn selector_picks_port_path_and_rejects_missing() {
        let candidates = vec![(1, 10, "9-2".to_string()), (1, 11, "9-3".to_string())];
        assert_eq!(
            select_candidate(&DeviceSelector::PortPath("9-3".to_string()), &candidates).unwrap(),
            (1, 11)
        );
        assert!(
            select_candidate(&DeviceSelector::PortPath("9-9".to_string()), &candidates).is_err()
        );
        assert_eq!(
            select_candidate(&DeviceSelector::BusAddress(1, 10), &candidates).unwrap(),
            (1, 10)
        );
        assert!(select_candidate(&DeviceSelector::BusAddress(1, 99), &candidates).is_err());
    }

    #[test]
    fn physical_selector_follows_address_changes_without_following_another_bus_or_port() {
        let selector = DeviceSelector::PhysicalPort(1, "9-2".to_owned());
        let before = [(1, 10, "9-2".to_owned())];
        let after = [
            (1, 10, "9-3".to_owned()),
            (2, 21, "9-2".to_owned()),
            (1, 22, "9-2".to_owned()),
        ];
        assert_eq!(select_candidate(&selector, &before), Ok((1, 10)));
        assert_eq!(select_candidate(&selector, &after), Ok((1, 22)));
        assert!(select_candidate(&selector, &after[..2]).is_err());
    }
}
