use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::thread;
use std::time::Duration;

use crate::image::parser::FwHeader;
use crate::log_verbose;
use crate::protocol::cbw_csw::*;
use crate::protocol::commands::*;
use crate::transport::{CswPolicy, UpgTransport};

const CHUNK_SIZE: u32 = 1024 * 1024;
/// Host-side memory-op chunk (fill/memtest/restore): one USB transfer each.
const MEM_FILL_CHUNK: u32 = 1024 * 1024;
const UPDATER_PROBE_DELAY: Duration = Duration::from_millis(30);
const OFFICIAL_UPG_CFG_RESERVED: [u8; 31] = [
    0xea, 0x00, 0x00, 0xbc, 0xf5, 0x44, 0x04, 0x50, 0xf5, 0x44, 0x04, 0x01, 0x00, 0x00, 0x00, 0x18,
    0x73, 0xdf, 0x05, 0x50, 0xf5, 0x44, 0x04, 0x40, 0xfe, 0xf1, 0x00, 0x18, 0x73, 0xdf, 0x05,
];

#[derive(Clone, Debug)]
pub struct BurnOptions {
    pub selected_parts: Vec<String>,
    pub reset_after_burn: bool,
    pub burn_timeout: Duration,
    /// Cooperative cancellation. When the flag is set, the burn loop aborts
    /// at the next chunk boundary and returns a "cancelled" error, leaving
    /// the device in upgrade mode so the user can retry.
    pub cancel: Option<Arc<AtomicBool>>,
    /// Experimental force upgrade (AiBurn "强制升级").
    ///
    /// Uses `UPG_MODE_BURN_IMG_FORCE` instead of `UPG_MODE_FULL_DISK_UPGRADE`
    /// and skips the post-burn reset (the two are mutually exclusive).
    /// Requires the device-side force-upgrade switch (Luban/Luban-Lite
    /// config, official manual §2.1.4); not verified on hardware.
    pub force_upgrade: bool,
    /// Send `UPG_MODE_PARTITION_UPGRADE` instead of the full-disk mode.
    ///
    /// The D213 bootloader only stores/logs this byte; the actual write
    /// scope is the host-side `selected_parts` list.  This flag records the
    /// user's intent and is asserted by the wire tests.
    pub partition_upgrade: bool,
    /// Skip the updater components.  Use when the device is already in the
    /// vendor bootloader upgrade mode (`aicupg gotobl`); this avoids the
    /// BROM updater re-enumeration step.
    pub no_updater: bool,
}

impl Default for BurnOptions {
    fn default() -> Self {
        Self {
            selected_parts: ["spl", "env", "os"]
                .iter()
                .map(|part| (*part).to_string())
                .collect(),
            reset_after_burn: true,
            burn_timeout: Duration::from_secs(60),
            cancel: None,
            force_upgrade: false,
            partition_upgrade: false,
            no_updater: false,
        }
    }
}

/// Upgrade-mode byte for `SET_UPG_CFG` derived from burn options.
///
/// Pure helper so frontends and tests can assert the mode without a device.
pub fn upg_mode(options: &BurnOptions) -> u8 {
    if options.force_upgrade {
        UPG_MODE_BURN_IMG_FORCE
    } else if options.partition_upgrade {
        UPG_MODE_PARTITION_UPGRADE
    } else {
        UPG_MODE_FULL_DISK_UPGRADE
    }
}

/// Human-readable upgrade-mode name for stage logs.
pub fn upg_mode_name(options: &BurnOptions) -> &'static str {
    mode_name(upg_mode(options))
}

fn mode_name(mode: u8) -> &'static str {
    match mode {
        UPG_MODE_BURN_IMG_FORCE => "force upgrade mode (BURN_IMG_FORCE, experimental)",
        UPG_MODE_PARTITION_UPGRADE => "partition upgrade mode",
        _ => "full-disk upgrade mode",
    }
}

pub fn is_cancelled(options: &BurnOptions) -> bool {
    options
        .cancel
        .as_ref()
        .is_some_and(|flag| flag.load(Ordering::SeqCst))
}

fn check_cancelled(
    options: &BurnOptions,
    callback: &mut Option<&mut BurnCallback<'_>>,
) -> Result<(), String> {
    if is_cancelled(options) {
        emit(
            callback,
            BurnEvent::Log("Burn cancelled by user".to_string()),
        );
        return Err("Burn cancelled by user".to_string());
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub enum BurnEvent {
    Log(String),
    Stage(String),
    ComponentStarted {
        name: String,
        partition: String,
        size: usize,
    },
    ComponentProgress {
        name: String,
        sent: usize,
        total: usize,
    },
    OverallProgress {
        sent: usize,
        total: usize,
    },
    ComponentFinished {
        name: String,
    },
    Finished,
}

impl BurnEvent {
    pub fn to_json(&self, elapsed: Duration) -> serde_json::Value {
        use serde_json::json;
        let elapsed_secs = elapsed.as_secs_f64();
        let rate = |sent: usize| sent as f64 / elapsed_secs.max(0.001);
        match self {
            Self::Log(line) => json!({ "type": "log", "line": line, "elapsed_secs": elapsed_secs }),
            Self::Stage(line) => {
                json!({ "type": "stage", "line": line, "elapsed_secs": elapsed_secs })
            }
            Self::ComponentStarted {
                name,
                partition,
                size,
            } => {
                json!({ "type": "component_started", "name": name, "partition": partition, "size": size, "elapsed_secs": elapsed_secs })
            }
            Self::ComponentProgress { name, sent, total } => {
                json!({ "type": "component_progress", "name": name, "sent": sent, "total": total, "elapsed_secs": elapsed_secs, "rate_bps": rate(*sent) })
            }
            Self::OverallProgress { sent, total } => {
                json!({ "type": "overall_progress", "sent": sent, "total": total, "elapsed_secs": elapsed_secs, "rate_bps": rate(*sent) })
            }
            Self::ComponentFinished { name } => {
                json!({ "type": "component_finished", "name": name, "elapsed_secs": elapsed_secs })
            }
            Self::Finished => json!({ "type": "finished", "elapsed_secs": elapsed_secs }),
        }
    }
}

pub type BurnCallback<'a> = dyn FnMut(BurnEvent) + Send + 'a;

#[derive(Clone, Debug)]
struct UpgResponse {
    payload: Vec<u8>,
}

/// Transport independent UPG device.
///
/// Holds the command/burn protocol; the transport only moves CBW/CSW
/// transactions between host and device.
pub struct UpgDevice<T: UpgTransport> {
    transport: T,
}

impl<T: UpgTransport> UpgDevice<T> {
    pub(crate) fn new(transport: T) -> Self {
        Self { transport }
    }

    pub fn transport_name(&self) -> &'static str {
        self.transport.transport_name()
    }

    pub(crate) fn transport_mut(&mut self) -> &mut T {
        &mut self.transport
    }

    /// Box the transport so USB/UART devices share one type
    /// (`UpgDevice<Box<dyn UpgTransport>>`) at CLI call sites.
    pub fn into_boxed(self) -> UpgDevice<Box<dyn UpgTransport>>
    where
        T: 'static,
    {
        UpgDevice {
            transport: Box::new(self.transport),
        }
    }

    // ── High-level protocol helpers ────────────────────────────────────

    /// Send only a command header (no payload, no response read).
    /// Used as first step in multi-transaction commands.
    fn send_hdr(&mut self, cmd: u8, data_len: u32) -> Result<(), String> {
        let hdr = CmdHeader::new(cmd, data_len);
        self.transport
            .write_txn(hdr.to_bytes(), CswPolicy::Required)?;
        Ok(())
    }

    fn cmd_hdr_data_resp(
        &mut self,
        cmd: u8,
        payload: &[u8],
        resp_extra: usize,
    ) -> Result<UpgResponse, String> {
        self.cmd_hdr_data_resp_policy(cmd, payload, resp_extra, CswPolicy::Required)
    }

    fn cmd_hdr_data_resp_policy(
        &mut self,
        cmd: u8,
        payload: &[u8],
        resp_extra: usize,
        policy: CswPolicy,
    ) -> Result<UpgResponse, String> {
        self.send_hdr(cmd, payload.len() as u32)?;
        let csw = self.transport.write_txn(payload, policy)?;
        if policy == CswPolicy::AllowMissing && csw.is_none() {
            return Ok(UpgResponse {
                payload: Vec::new(),
            });
        }
        self.read_upg_response(cmd, resp_extra, policy)
    }

    fn cmd_hdr_resp(&mut self, cmd: u8, resp_extra: usize) -> Result<UpgResponse, String> {
        self.send_hdr(cmd, 0)?;
        self.read_upg_response(cmd, resp_extra, CswPolicy::Required)
    }

    fn read_upg_response(
        &mut self,
        cmd: u8,
        expected_payload_len: usize,
        policy: CswPolicy,
    ) -> Result<UpgResponse, String> {
        // Official AiBurn reads the 16-byte RESP packet first, then reads the
        // optional data packet separately. Reading header+payload in one CBW
        // makes some bootloaders answer the READ CBW with a failed CSW only.
        let header_data = match self.read_txn_policy(RESP_MIN_HDR_LEN as u32, policy) {
            Ok(data) => data,
            Err(e) if policy == CswPolicy::AllowMissing => {
                log_verbose!("  << No UPG response accepted by transaction policy: {}", e);
                return Ok(UpgResponse {
                    payload: Vec::new(),
                });
            }
            Err(e) => return Err(e),
        };
        let header = self.parse_resp_header(cmd, &header_data)?;
        let declared_len = header.data_length_val() as usize;
        let payload_len = if declared_len > 0 {
            declared_len
        } else {
            expected_payload_len
        };
        let payload = if payload_len > 0 {
            match self.read_txn_policy(payload_len as u32, policy) {
                Ok(data) => data,
                Err(e) if policy == CswPolicy::AllowMissing => {
                    log_verbose!("  << No UPG payload accepted by transaction policy: {}", e);
                    Vec::new()
                }
                Err(e) => return Err(e),
            }
        } else {
            Vec::new()
        };
        Ok(UpgResponse { payload })
    }

    fn read_txn_policy(&mut self, read_len: u32, policy: CswPolicy) -> Result<Vec<u8>, String> {
        self.transport.read_txn(read_len, policy)
    }

    /// Parse the 16-byte UPG response packet.
    fn parse_resp_header(&self, expected_cmd: u8, data: &[u8]) -> Result<RespHeader, String> {
        if data.len() < RESP_MIN_HDR_LEN {
            return Err("Response too short".to_string());
        }
        let resp = RespHeader::from_bytes(data)
            .ok_or_else(|| "Failed to parse response header".to_string())?;
        if !resp.is_ok() {
            return Err(format!(
                "Command 0x{:02x} failed, status: {}, magic=0x{:08x}",
                expected_cmd,
                resp.status_val(),
                resp.magic()
            ));
        }
        if resp.command() != 0 && resp.command() != expected_cmd {
            log_verbose!(
                "  << Warning: response command 0x{:02x} does not match request 0x{:02x}",
                resp.command(),
                expected_cmd
            );
        }
        Ok(resp)
    }

    // ── Public API ─────────────────────────────────────────────────────

    pub fn get_hwinfo(&mut self) -> Result<HwInfo, String> {
        let resp = self.cmd_hdr_resp(CMD_GET_HWINFO, 104)?;
        HwInfo::from_bytes(&resp.payload).ok_or_else(|| {
            format!(
                "Failed to parse HWINFO ({} payload bytes)",
                resp.payload.len()
            )
        })
    }

    /// Structured device info lines shared by CLI printing and GUI display.
    ///
    /// Previously `show_info()` printed directly, forcing GUI to capture
    /// stdout. Callers now render these lines themselves.
    pub fn device_info_lines(&mut self) -> Result<Vec<String>, String> {
        let hwinfo = self.get_hwinfo()?;
        let stage = match hwinfo.boot_stage() {
            0 => "ROM/BROM",
            1 => "U-Boot upgrade",
            _ => "unknown",
        };
        let chipid = hwinfo.chipid_val();
        let mut lines = vec![
            format!("Magic:        {}", hwinfo.magic_str()),
            format!("Init mode:    {:#x}", hwinfo.init_mode()),
            format!("Current mode: {:#x}", hwinfo.curr_mode()),
            format!("Boot stage:   {}", hwinfo.boot_stage()),
            format!("Boot phase:   {}", stage),
            format!(
                "Chip ID:      {:08x} {:08x} {:08x} {:08x}",
                chipid[0], chipid[1], chipid[2], chipid[3]
            ),
        ];
        if let Ok(media) = self.get_storage_media() {
            lines.push(format!("Storage media: {}", media));
        }
        Ok(lines)
    }

    pub fn device_info_text(&mut self) -> Result<String, String> {
        Ok(self.device_info_lines()?.join("\n"))
    }

    pub fn verify_upgrade_stage(&mut self, no_updater: bool) -> Result<String, String> {
        let info = self
            .get_hwinfo()
            .map_err(|error| format!("HWINFO probe failed: {error}"))?;
        if info.magic_str() != "HWINFO" {
            return Err(format!(
                "Unrecognized HWINFO signature {:?}; no firmware sent",
                info.magic_str()
            ));
        }
        let expected = u32::from(no_updater);
        let phase = if no_updater {
            "U-Boot upgrade"
        } else {
            "ROM/BROM"
        };
        if info.boot_stage() != expected {
            return Err(format!(
                "Expected {phase} (Boot stage={expected}), got Boot stage={}; no firmware sent",
                info.boot_stage()
            ));
        }
        Ok(format!(
            "{phase}, Boot stage={}, Init mode={:#x}",
            info.boot_stage(),
            info.init_mode()
        ))
    }

    pub fn set_upg_cfg(&mut self, mode: u8) -> Result<(), String> {
        let mut cfg = [0u8; 32];
        cfg[0] = mode;
        cfg[1..].copy_from_slice(&OFFICIAL_UPG_CFG_RESERVED);
        self.send_hdr(CMD_SET_UPG_CFG, (cfg.len() + 4) as u32)?;
        self.transport
            .write_txn(&(cfg.len() as u32).to_le_bytes(), CswPolicy::Required)?;
        let write_csw = self.transport.write_txn(&cfg, CswPolicy::Required)?;
        let response = self.read_txn_policy(RESP_MIN_HDR_LEN as u32, CswPolicy::Required)?;
        if let Some(csw) = write_csw {
            if csw.matches_padded_ack(&response) {
                log_verbose!("SET_UPG_CFG acknowledged with a copy of the configuration write CSW");
                return Ok(());
            }
        }
        let header = self.parse_resp_header(CMD_SET_UPG_CFG, &response)?;
        if header.data_length_val() != 0 {
            return Err("SET_UPG_CFG returned unexpected response data".to_string());
        }
        Ok(())
    }

    pub fn set_fwc_meta(&mut self, meta: &FwcMeta) -> Result<(), String> {
        let _resp = self.cmd_hdr_data_resp(CMD_SET_FWC_META, meta.to_bytes(), 0)?;
        Ok(())
    }

    pub fn get_block_size(&mut self) -> Result<u32, String> {
        let resp = self.cmd_hdr_resp(CMD_GET_BLOCK_SIZE, 4)?;
        if resp.payload.len() < 4 {
            return Err(format!(
                "Block size response too short: {} bytes",
                resp.payload.len()
            ));
        }
        let block_size = u32::from_le_bytes(resp.payload[0..4].try_into().unwrap());
        Ok(block_size)
    }

    fn start_fwc_data(&mut self, total_len: usize) -> Result<(), String> {
        self.send_hdr(CMD_SEND_FWC_DATA, total_len as u32)
    }

    fn write_fwc_data_chunk(&mut self, chunk: &[u8], policy: CswPolicy) -> Result<(), String> {
        let csw = self.transport.write_txn(chunk, policy)?;
        if policy == CswPolicy::AllowMissing && csw.is_none() {
            let _ = self
                .transport
                .drain_rx(Duration::from_millis(50), 64 * 1024);
        }
        Ok(())
    }

    fn finish_fwc_data(&mut self, policy: CswPolicy) -> Result<(), String> {
        let _resp = self.read_upg_response(CMD_SEND_FWC_DATA, 0, policy)?;
        Ok(())
    }

    pub fn set_upg_end(&mut self) -> Result<(), String> {
        let mut payload = [0u8; 36];
        payload[0..4].copy_from_slice(&32u32.to_le_bytes());
        let _resp =
            self.cmd_hdr_data_resp_policy(CMD_SET_UPG_END, &payload, 0, CswPolicy::AllowMissing)?;
        Ok(())
    }

    pub fn run_shell(&mut self, cmd_str: &str) -> Result<(), String> {
        // Device shell buffer is 128 B and the string must arrive in one
        // packet (basic_cmd.c run_shell_str_cmd_write_input_data).
        let payload = shell_request(cmd_str)?;
        let _resp = self.cmd_hdr_data_resp(CMD_RUN_SHELL_STR, &payload, 0)?;
        Ok(())
    }

    pub fn reset(&mut self) -> Result<(), String> {
        self.run_shell("reset")
    }

    pub fn get_storage_media(&mut self) -> Result<String, String> {
        let resp = self.cmd_hdr_resp(CMD_GET_STORAGE_MEDIA, 64)?;
        let media = String::from_utf8_lossy(&resp.payload)
            .trim_end_matches('\0')
            .to_string();
        Ok(media)
    }

    /// Parsed `GET_STORAGE_MEDIA` list (68-byte `struct storage_media`
    /// entries). The legacy [`UpgDevice::get_storage_media`] string form
    /// stays for existing callers.
    pub fn list_storage_media(&mut self) -> Result<Vec<StorageMedia>, String> {
        let bytes =
            self.read_storage_response(CMD_GET_STORAGE_MEDIA, &[], 5 * STORAGE_MEDIA_SIZE)?;
        if !bytes.len().is_multiple_of(STORAGE_MEDIA_SIZE) {
            return Err(format!(
                "Invalid storage list length: {} bytes",
                bytes.len()
            ));
        }
        let media = StorageMedia::parse_list(&bytes);
        if media.iter().any(|entry| entry.media_type.is_empty()) {
            return Err("Storage list contains an invalid media type".into());
        }
        Ok(media)
    }

    fn read_storage_response(
        &mut self,
        cmd: u8,
        request: &[u8],
        max: usize,
    ) -> Result<Vec<u8>, String> {
        self.send_hdr(cmd, request.len() as u32)?;
        if !request.is_empty() {
            self.transport.write_txn(request, CswPolicy::Required)?;
        }
        let header = self
            .transport
            .read_txn(RESP_MIN_HDR_LEN as u32, CswPolicy::Required)?;
        let declared = self.parse_resp_header(cmd, &header)?.data_length_val();
        if declared as usize > max {
            return Err(format!(
                "Storage command {cmd:#04x} returned {declared} bytes, maximum {max}"
            ));
        }
        if declared == 0 {
            return Ok(Vec::new());
        }
        let bytes = self.transport.read_txn(declared, CswPolicy::Required)?;
        if bytes.len() != declared as usize {
            return Err(format!(
                "Storage command {cmd:#04x} returned {} bytes, expected {declared}",
                bytes.len()
            ));
        }
        Ok(bytes)
    }

    pub fn read_partition_table(&mut self, media: &StorageMedia) -> Result<String, String> {
        if !matches!(media.media_type.as_str(), "mmc" | "spi-nor" | "spi-nand") {
            return Err("Partition table query requires mmc, spi-nor or spi-nand".into());
        }
        let bytes = self.read_storage_response(CMD_GET_PARTITION_TABLE, &media.to_bytes(), 128)?;
        let end = bytes
            .iter()
            .position(|byte| *byte == 0)
            .unwrap_or(bytes.len());
        if end == 0 {
            return Err("Bootloader reported an empty partition table".into());
        }
        String::from_utf8(bytes[..end].to_vec())
            .map_err(|error| format!("Invalid partition table text: {error}"))
    }

    /// `WRITE` (0x02): write `data` to device memory at `addr`.
    pub fn write_memory(&mut self, addr: u32, data: &[u8]) -> Result<(), String> {
        let payload = write_mem_request(addr, data);
        let _resp = self.cmd_hdr_data_resp(CMD_WRITE, &payload, 0)?;
        Ok(())
    }

    /// `READ` (0x03): read `len` bytes of device memory at `addr`.
    pub fn read_memory(&mut self, addr: u32, len: u32) -> Result<Vec<u8>, String> {
        let payload = read_mem_request(addr, len);
        let resp = self.cmd_hdr_data_resp(CMD_READ, &payload, len as usize)?;
        if resp.payload.len() != len as usize {
            return Err(format!(
                "READ returned {} bytes, expected {}",
                resp.payload.len(),
                len
            ));
        }
        Ok(resp.payload)
    }

    /// `EXEC` (0x04): call the function at `addr` (no arguments).
    pub fn exec_address(&mut self, addr: u32) -> Result<(), String> {
        let payload = exec_request(addr);
        let _resp = self.cmd_hdr_data_resp(CMD_EXEC, &payload, 0)?;
        Ok(())
    }

    /// Fill `[addr, addr+len)` with the byte `value` (official `fill`
    /// semantics: "memory set the area with byte value").
    ///
    /// No dedicated UPG fill command exists in the public SDK, so this loops
    /// `WRITE` (0x02) in 1 MiB chunks (single USB transfer each; the device
    /// accumulates multi-packet writes).
    pub fn fill_memory(&mut self, addr: u32, len: u32, value: u8) -> Result<(), String> {
        let end = addr
            .checked_add(len)
            .ok_or_else(|| format!("fill range overflow: {:#x} + {:#x}", addr, len))?;
        if len == 0 {
            return Err("fill length must be > 0".to_string());
        }
        let mut offset = addr;
        while offset < end {
            let chunk = (end - offset).min(MEM_FILL_CHUNK) as usize;
            self.write_memory(offset, &vec![value; chunk])?;
            offset += chunk as u32;
        }
        Ok(())
    }

    /// Fill `[addr, addr+len)` with the 4-byte LE `value` pattern, chunked.
    /// Word-pattern counterpart of [`UpgDevice::fill_memory`], used by the
    /// memory test (official `fill` itself is byte-oriented).
    fn fill_words(&mut self, addr: u32, len: u32, value: u32) -> Result<(), String> {
        let end = addr
            .checked_add(len)
            .ok_or_else(|| format!("fill range overflow: {:#x} + {:#x}", addr, len))?;
        let pattern = value.to_le_bytes();
        let mut offset = addr;
        while offset < end {
            let chunk = (end - offset).min(MEM_FILL_CHUNK) as usize;
            let mut data = Vec::with_capacity(chunk);
            while data.len() < chunk {
                let take = (chunk - data.len()).min(4);
                data.extend_from_slice(&pattern[..take]);
            }
            self.write_memory(offset, &data)?;
            offset += chunk as u32;
        }
        Ok(())
    }

    /// Host-side memory test over `READ`/`WRITE`: saves the original content,
    /// writes + verifies each pattern (`FFFFFFFF/00000000/AAAAAAAA/55555555`,
    /// repeated `rounds` times), then restores and re-verifies the original.
    ///
    /// There is no `memtest` UPG command in the public SDK (`mtest` exists
    /// only as a U-Boot shell word, not a protocol handler), so the pattern
    /// loop runs on the host. Destructive by nature: avoid bootloader-reserved
    /// RAM, and expect a reboot if the device crashes mid-test.
    pub fn memtest_memory(&mut self, addr: u32, len: u32, rounds: u32) -> Result<(), String> {
        let _end = addr
            .checked_add(len)
            .ok_or_else(|| format!("memtest range overflow: {:#x} + {:#x}", addr, len))?;
        if len == 0 {
            return Err("memtest length must be > 0".to_string());
        }
        if rounds == 0 {
            return Err("memtest rounds must be >= 1".to_string());
        }
        const PATTERNS: [u32; 4] = [0xFFFF_FFFF, 0x0000_0000, 0xAAAA_AAAA, 0x5555_5555];
        let original = self.read_memory(addr, len)?;
        for _ in 0..rounds {
            for pattern in PATTERNS {
                self.fill_words(addr, len, pattern)?;
                let back = self.read_memory(addr, len)?;
                verify_pattern(addr, pattern, &back)?;
            }
        }
        self.write_chunks(addr, &original)?;
        let restored = self.read_memory(addr, len)?;
        if restored != original {
            return Err(format!(
                "memtest restore mismatch at {:#x} ({} bytes)",
                addr, len
            ));
        }
        Ok(())
    }

    /// Write `data` at `addr` in bounded chunks (shared by fill/restore).
    fn write_chunks(&mut self, addr: u32, data: &[u8]) -> Result<(), String> {
        let mut offset = 0usize;
        while offset < data.len() {
            let chunk = (data.len() - offset).min(MEM_FILL_CHUNK as usize);
            self.write_memory(
                addr.checked_add(offset as u32).ok_or_else(|| {
                    format!("write range overflow at {:#x} + {:#x}", addr, offset)
                })?,
                &data[offset..offset + chunk],
            )?;
            offset += chunk;
        }
        Ok(())
    }

    /// `GET_STORAGE_GEOME` (0x1A): 24-byte geometry for `media`.
    pub fn get_storage_geometry(
        &mut self,
        media: &StorageMedia,
    ) -> Result<StorageGeometry, String> {
        let bytes = self.read_storage_response(
            CMD_GET_STORAGE_GEOME,
            &media.to_bytes(),
            STORAGE_GEOMETRY_SIZE,
        )?;
        StorageGeometry::from_bytes(&bytes)
            .ok_or_else(|| format!("Geometry response too short: {} bytes", bytes.len()))
    }

    /// `ERASE_STORAGE` (0x1B): synchronous erase described by `args`
    /// (units follow the geometry command: bytes on Flash, sectors on MMC).
    pub fn erase_storage(&mut self, args: &StorageEraseArgs) -> Result<(), String> {
        let _resp = self.cmd_hdr_data_resp(CMD_ERASE_STORAGE, &args.to_bytes(), 0)?;
        Ok(())
    }

    pub fn get_device_log(&mut self) -> Result<String, String> {
        let size_resp = self.cmd_hdr_resp(CMD_GET_LOG_SIZE, 4)?;
        if size_resp.payload.len() < 4 {
            return Err(format!(
                "Log size response too short: {} bytes",
                size_resp.payload.len()
            ));
        }
        let size = u32::from_le_bytes(size_resp.payload[0..4].try_into().unwrap()) as usize;
        if size == 0 {
            return Ok(String::new());
        }
        let data_resp = self.cmd_hdr_resp(CMD_GET_LOG_DATA, size)?;
        Ok(String::from_utf8_lossy(&data_resp.payload).to_string())
    }

    pub fn show_info(&mut self) -> Result<(), String> {
        for line in self.device_info_lines()? {
            println!("  {}", line);
        }
        Ok(())
    }

    pub fn burn_image(
        &mut self,
        img_data: &[u8],
        metas: &[FwcMeta],
        _header: &FwHeader,
    ) -> Result<(), String> {
        let options = BurnOptions {
            selected_parts: default_burn_parts(metas),
            ..BurnOptions::default()
        };
        self.burn_image_with_options(img_data, metas, &options, None)
    }

    pub fn burn_image_with_options(
        &mut self,
        img_data: &[u8],
        metas: &[FwcMeta],
        options: &BurnOptions,
        mut callback: Option<&mut BurnCallback<'_>>,
    ) -> Result<(), String> {
        check_cancelled(options, &mut callback)?;
        let plan = plan_burn(img_data, metas, options)?;
        if options.no_updater {
            let stage = self.verify_upgrade_stage(true)?;
            emit(&mut callback, BurnEvent::Log(stage));
            check_cancelled(options, &mut callback)?;
        }
        let classified = classify_components(metas, &options.selected_parts);
        for line in format_plan_lines(&plan) {
            emit(&mut callback, BurnEvent::Log(line));
        }
        log_verbose!("{}", format_plan_lines(&plan).join("\n"));
        emit(
            &mut callback,
            BurnEvent::Stage("Build component plan".to_string()),
        );

        let total_bytes = plan.total_bytes;
        let mut overall_sent = 0usize;

        // In bootloader upgrade mode the updater payload is neither needed
        // nor accepted reliably; the caller opts in with --no-updater.
        let need_updater = !options.no_updater;
        let updater_count = classified
            .iter()
            .filter(|c| c.kind == ComponentKind::Updater)
            .count();
        if updater_count > 0 && need_updater {
            emit(
                &mut callback,
                BurnEvent::Stage("Send updater components".to_string()),
            );
            let updater_components: Vec<_> = classified
                .iter()
                .filter(|c| c.kind == ComponentKind::Updater)
                .collect();
            let updater_last_index = updater_components.len().saturating_sub(1);
            for (index, component) in updater_components.iter().enumerate() {
                check_cancelled(options, &mut callback)?;
                let executable = component
                    .meta
                    .attr_str()
                    .split(';')
                    .any(|attr| attr == "run");
                let allow_final_response_no_csw =
                    index == updater_last_index || (plan.uses_header_media && executable);
                self.send_component(
                    img_data,
                    options,
                    component,
                    allow_final_response_no_csw,
                    plan.uses_header_media,
                    &mut overall_sent,
                    total_bytes,
                    &mut callback,
                )?;
                if index < updater_last_index {
                    thread::sleep(UPDATER_PROBE_DELAY);
                    emit(
                        &mut callback,
                        BurnEvent::Stage("Probe bootloader between updater components".to_string()),
                    );
                    let probe = self.get_hwinfo().or_else(|error| {
                        if plan.uses_header_media && executable {
                            self.transport.reconnect(options.burn_timeout)?;
                            self.get_hwinfo()
                        } else {
                            Err(error)
                        }
                    });
                    if let Err(e) = probe {
                        return Err(format!(
                            "Bootloader probe between updater components failed: {}",
                            e
                        ));
                    }
                }
            }
            emit(
                &mut callback,
                BurnEvent::Stage("Wait for bootloader reconnect".to_string()),
            );
            if let Err(e) = self.transport.reconnect(options.burn_timeout) {
                emit(
                    &mut callback,
                    BurnEvent::Log(format!(
                        "Warning: updater reconnect was not observed: {}",
                        e
                    )),
                );
            }
            emit(
                &mut callback,
                BurnEvent::Stage("Probe bootloader after reconnect".to_string()),
            );
            let hwinfo = self
                .get_hwinfo()
                .map_err(|error| format!("Bootloader probe after reconnect failed: {}", error))?;
            if plan.uses_header_media && hwinfo.boot_stage() != 1 {
                return Err(format!(
                    "Expected U-Boot upgrade mode after SPL, got stage {}",
                    hwinfo.boot_stage()
                ));
            }
        } else if updater_count > 0 {
            emit(
                &mut callback,
                BurnEvent::Log(
                    "Device is already in bootloader upgrade mode; skipping updater components."
                        .to_string(),
                ),
            );
        } else {
            emit(
                &mut callback,
                BurnEvent::Log(
                    "No updater components found; continuing with target stage on current connection."
                        .to_string(),
                ),
            );
        }

        check_cancelled(options, &mut callback)?;
        emit(
            &mut callback,
            BurnEvent::Stage(format!("Set {}", plan.mode_name())),
        );
        self.set_upg_cfg(plan.mode)?;

        if let Some(info) = classified
            .iter()
            .find(|c| c.kind == ComponentKind::ImageInfo)
        {
            self.send_component(
                img_data,
                options,
                info,
                false,
                plan.uses_header_media,
                &mut overall_sent,
                total_bytes,
                &mut callback,
            )?;
        } else {
            emit(
                &mut callback,
                BurnEvent::Log("Warning: no image.info component found".to_string()),
            );
        }

        let selected: Vec<_> = classified
            .iter()
            .filter(|c| c.kind == ComponentKind::Target && c.selected)
            .collect();
        if selected.is_empty() {
            return Err("No selected target components to burn".to_string());
        }
        for component in selected {
            check_cancelled(options, &mut callback)?;
            self.send_component(
                img_data,
                options,
                component,
                false,
                plan.uses_header_media,
                &mut overall_sent,
                total_bytes,
                &mut callback,
            )?;
        }

        emit(&mut callback, BurnEvent::Stage("End upgrade".to_string()));
        self.set_upg_end()?;
        // Force upgrade and post-burn reset are mutually exclusive: the
        // device stays in upgrade mode so the forced image can be verified.
        let do_reset = options.reset_after_burn && !options.force_upgrade;
        if options.force_upgrade {
            emit(
                &mut callback,
                BurnEvent::Log("Force upgrade: skipping reset (mutually exclusive)".to_string()),
            );
        }
        if do_reset {
            emit(&mut callback, BurnEvent::Stage("Reset device".to_string()));
            if let Err(e) = self.reset() {
                emit(
                    &mut callback,
                    BurnEvent::Log(format!("Warning: reset failed: {}", e)),
                );
            }
        }
        emit(&mut callback, BurnEvent::Finished);

        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn send_component(
        &mut self,
        img_data: &[u8],
        options: &BurnOptions,
        component: &FirmwareComponent<'_>,
        allow_final_no_csw: bool,
        uses_header_media: bool,
        overall_sent: &mut usize,
        overall_total: usize,
        callback: &mut Option<&mut BurnCallback<'_>>,
    ) -> Result<(), String> {
        let meta = component.meta;
        let name = meta.name_str();
        let size = meta.size_val() as usize;
        let offset = meta.offset_val() as usize;
        let crc_expected = meta.crc_val();
        let end = offset
            .checked_add(size)
            .ok_or_else(|| format!("{} offset/size overflow", name))?;
        if end > img_data.len() {
            return Err(format!(
                "{} image range out of bounds: offset={:#x}, size={}, image_len={}",
                name,
                offset,
                size,
                img_data.len()
            ));
        }

        emit(
            callback,
            BurnEvent::ComponentStarted {
                name: name.to_string(),
                partition: meta.partition_str().to_string(),
                size,
            },
        );
        emit(
            callback,
            BurnEvent::Log(format!(
                "Meta: {} (partition={}, offset={:#x}, size={}, crc=0x{:08x})",
                name,
                meta.partition_str(),
                offset,
                size,
                crc_expected
            )),
        );

        self.set_fwc_meta(meta)?;

        let block_size = if uses_header_media {
            self.get_block_size()?
        } else {
            self.get_block_size().unwrap_or(2048)
        };
        if uses_header_media && !(1..=CHUNK_SIZE).contains(&block_size) {
            return Err(format!(
                "{}: invalid device block size {}",
                name, block_size
            ));
        }
        emit(
            callback,
            BurnEvent::Log(format!("Block size: {}", block_size)),
        );

        let mut data_sent = 0usize;
        let base_chunk = if component.kind == ComponentKind::Updater {
            (block_size as usize).saturating_mul(512).max(512)
        } else {
            CHUNK_SIZE as usize
        };
        let transport_chunk = self.transport.max_write_chunk(block_size).max(1);
        let streams_blocks = uses_header_media
            && component.kind == ComponentKind::Target
            && meta.attr_str().split(';').any(|attr| attr == "ubi");
        let alignment = if uses_header_media && !streams_blocks {
            block_size as usize
        } else {
            1
        };
        let mut chunk_max = base_chunk.min(transport_chunk);
        chunk_max -= chunk_max % alignment;
        if chunk_max == 0 {
            return Err(format!(
                "{}: device block size exceeds the transport chunk limit",
                name
            ));
        }
        log_verbose!(
            "    Write chunk: {} bytes ({})",
            chunk_max,
            self.transport.transport_name()
        );
        self.start_fwc_data(size)?;
        while data_sent < size {
            check_cancelled(options, callback)?;
            let chunk_end = (data_sent + chunk_max).min(size);
            let chunk_offset = offset + data_sent;
            let chunk_size = chunk_end - data_sent;
            let chunk_data = &img_data[chunk_offset..chunk_offset + chunk_size];

            if chunk_size.is_multiple_of(alignment) {
                self.write_fwc_data_chunk(chunk_data, CswPolicy::Required)?;
            } else {
                let mut padded = chunk_data.to_vec();
                padded.resize(chunk_size.next_multiple_of(alignment), 0);
                self.write_fwc_data_chunk(&padded, CswPolicy::Required)?;
            }
            data_sent += chunk_size;
            *overall_sent += chunk_size;
            log_verbose!(
                "    {}: {}/{} ({:.1}%)",
                name,
                data_sent,
                size,
                (data_sent as f64 / size as f64) * 100.0
            );
            emit(
                callback,
                BurnEvent::ComponentProgress {
                    name: name.to_string(),
                    sent: data_sent,
                    total: size,
                },
            );
            emit(
                callback,
                BurnEvent::OverallProgress {
                    sent: *overall_sent,
                    total: overall_total,
                },
            );
        }

        let finish_policy = if allow_final_no_csw {
            CswPolicy::AllowMissing
        } else {
            CswPolicy::Required
        };
        self.finish_fwc_data(finish_policy)?;

        let actual_crc = crc32fast::hash(&img_data[offset..end]);
        if actual_crc != crc_expected {
            return Err(format!(
                "{}: CRC mismatch (expected 0x{:08x}, actual 0x{:08x})",
                name, crc_expected, actual_crc
            ));
        }
        if uses_header_media && !allow_final_no_csw {
            let device_crc = self.fwc_result(CMD_GET_FWC_CRC)?;
            if device_crc != crc_expected {
                return Err(format!(
                    "{}: device CRC mismatch (expected 0x{:08x}, actual 0x{:08x})",
                    name, crc_expected, device_crc
                ));
            }
            for (cmd, action) in [
                (CMD_GET_FWC_BURN_RESULT, "burn"),
                (CMD_GET_FWC_RUN_RESULT, "run"),
            ] {
                let result = self.fwc_result(cmd)?;
                if result != 0 {
                    return Err(format!("{}: device {} result {:#x}", name, action, result));
                }
            }
        }
        emit(
            callback,
            BurnEvent::Log(format!("CRC OK (0x{:08x})", actual_crc)),
        );
        emit(
            callback,
            BurnEvent::ComponentFinished {
                name: name.to_string(),
            },
        );
        Ok(())
    }

    fn fwc_result(&mut self, cmd: u8) -> Result<u32, String> {
        let response = self.cmd_hdr_resp(cmd, 4)?;
        let bytes: [u8; 4] = response.payload.as_slice().try_into().map_err(|_| {
            format!(
                "Command 0x{:02x} returned an invalid FWC result length",
                cmd
            )
        })?;
        Ok(u32::from_le_bytes(bytes))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ComponentKind {
    Updater,
    ImageInfo,
    Target,
    Other,
}

struct FirmwareComponent<'a> {
    meta: &'a FwcMeta,
    kind: ComponentKind,
    selected: bool,
}

fn classify_components<'a>(
    metas: &'a [FwcMeta],
    selected_parts: &[String],
) -> Vec<FirmwareComponent<'a>> {
    metas
        .iter()
        .map(|meta| {
            let name = meta.name_str();
            let kind = if name.starts_with("image.updater.") {
                ComponentKind::Updater
            } else if name == "image.info" {
                ComponentKind::ImageInfo
            } else if name.starts_with("image.target.") {
                ComponentKind::Target
            } else {
                ComponentKind::Other
            };
            let selected =
                kind != ComponentKind::Target || target_part_selected(meta, selected_parts);
            FirmwareComponent {
                meta,
                kind,
                selected,
            }
        })
        .collect()
}

fn target_part_selected(meta: &FwcMeta, selected_parts: &[String]) -> bool {
    selected_parts
        .iter()
        .any(|part| target_part_matches(meta, part))
}

fn target_part_matches(meta: &FwcMeta, part: &str) -> bool {
    let part = part.trim();
    let partition = meta.partition_str();
    let target_name = meta
        .name_str()
        .strip_prefix("image.target.")
        .unwrap_or_else(|| meta.name_str());
    partition == part || target_name == part || meta.name_str() == part
}

pub fn default_burn_target(name: &str, media: &str) -> bool {
    name.strip_prefix("image.target.")
        .is_some_and(|part| media.is_empty() || ["spl", "env", "os"].contains(&part))
}

pub fn default_burn_parts(metas: &[FwcMeta]) -> Vec<String> {
    metas
        .iter()
        .filter(|meta| default_burn_target(meta.name_str(), meta.partition_media()))
        .map(|meta| meta.name_str().to_string())
        .collect()
}

/// One component in a validated host-side burn plan.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BurnPlanComponent {
    pub kind: &'static str,
    pub name: String,
    pub partition: String,
    pub media: String,
    pub size: u32,
    pub crc: u32,
    pub selected: bool,
}

/// Validated host-side burn plan.
///
/// The `mode` byte is informational to the D213 bootloader (it only stores
/// and logs `SET_UPG_CFG`); the selected target components are the real
/// write-scope filter.  See `nand_fwc.c`/`fwc_cmd.c` in Luban-Lite:
/// `set_fwc_meta_cmd_end` resolves only the FWC's own partition and
/// `nand_fwc_start` parses only that partition string.
#[derive(Clone, Debug)]
pub struct BurnPlan {
    pub components: Vec<BurnPlanComponent>,
    pub mode: u8,
    pub total_bytes: usize,
    uses_header_media: bool,
}

impl BurnPlan {
    pub fn mode_name(&self) -> &'static str {
        mode_name(self.mode)
    }

    pub fn to_json(&self) -> serde_json::Value {
        use serde_json::json;
        let components = self.components.iter().map(|component| json!({
            "kind": component.kind, "name": component.name, "partition": component.partition,
            "media": component.media, "size": component.size, "crc": format!("{:08x}", component.crc),
            "selected": component.selected,
        })).collect::<Vec<_>>();
        json!({ "mode": self.mode, "mode_name": self.mode_name(), "total_bytes": self.total_bytes, "components": components })
    }
}

/// Validate the image and selection, and build the exact component plan.
///
/// This never touches a device: callers can print the plan before burning.
pub fn plan_burn(
    img_data: &[u8],
    metas: &[FwcMeta],
    options: &BurnOptions,
) -> Result<BurnPlan, String> {
    if options.selected_parts.is_empty() {
        return Err("No target partitions selected".to_string());
    }
    let mut seen = std::collections::BTreeSet::new();
    for part in &options.selected_parts {
        let part = part.trim();
        if part.is_empty() {
            return Err("Empty partition name in selection".to_string());
        }
        if !seen.insert(part.to_string()) {
            return Err(format!("Duplicate partition '{}' in selection", part));
        }
    }

    let classified = classify_components(metas, &options.selected_parts);
    let header = FwHeader::from_bytes(img_data);
    let image_media = header
        .as_ref()
        .filter(|header| header.magic_str() == "AIC.FW")
        .map_or("", FwHeader::media_type_str);
    let mut uses_header_media = false;
    let mut info_is_header = false;
    let mut names = std::collections::BTreeSet::new();
    let mut target_parts = Vec::new();
    let mut info_count = 0usize;
    let mut selected_count = 0usize;
    let mut total = 0usize;
    let mut components = Vec::with_capacity(classified.len());

    for component in &classified {
        let meta = component.meta;
        let name = meta.name_str();
        if name.is_empty() {
            return Err("META entry with an empty name".to_string());
        }
        if !names.insert(name.to_string()) {
            return Err(format!("Duplicate META component '{}'", name));
        }
        if meta.magic_str() != "META" {
            return Err(format!(
                "{}: invalid META magic '{}'",
                name,
                meta.magic_str()
            ));
        }
        let size = meta.size_val();
        let offset = meta.offset_val() as usize;
        let end = offset
            .checked_add(size as usize)
            .ok_or_else(|| format!("{}: offset/size overflow", name))?;
        if size == 0 || end > img_data.len() {
            return Err(format!(
                "{}: image range out of bounds (offset={:#x}, size={}, image_len={})",
                name,
                offset,
                size,
                img_data.len()
            ));
        }
        let actual = crc32fast::hash(&img_data[offset..end]);
        if actual != meta.crc_val() {
            return Err(format!(
                "{}: CRC mismatch (expected 0x{:08x}, actual 0x{:08x})",
                name,
                meta.crc_val(),
                actual
            ));
        }

        let mut media = meta.partition_media();
        let kind = match component.kind {
            ComponentKind::Updater => {
                if !media.is_empty() && media != "ram" {
                    return Err(format!("{}: updater must be a RAM component", name));
                }
                "updater"
            }
            ComponentKind::ImageInfo => {
                info_count += 1;
                info_is_header =
                    offset == 0 && size as usize == crate::image::parser::FW_HEADER_SIZE;
                if !media.is_empty() && media != "ram" {
                    return Err(format!("{}: image.info must be a RAM component", name));
                }
                "image.info"
            }
            ComponentKind::Target => {
                if meta.partition_str().is_empty() {
                    return Err(format!("{}: target has no partition name", name));
                }
                if meta.uses_image_media() {
                    if !matches!(image_media, "spi-nand" | "spi-nor" | "mmc") {
                        return Err(format!(
                            "{}: unsupported image storage media '{}'",
                            name, image_media
                        ));
                    }
                    media = image_media;
                    uses_header_media = true;
                } else if media.is_empty() || media == "ram" {
                    return Err(format!("{}: target has no storage media", name));
                }
                target_parts.push(meta);
                if component.selected {
                    selected_count += 1;
                }
                "target"
            }
            ComponentKind::Other => {
                return Err(format!("{}: unsupported META component", name));
            }
        };
        let selected = component.selected && !(options.no_updater && kind == "updater");
        if selected {
            total += size as usize;
        }
        components.push(BurnPlanComponent {
            kind,
            name: name.to_string(),
            partition: meta.partition_str().to_string(),
            media: media.to_string(),
            size,
            crc: meta.crc_val(),
            selected,
        });
    }

    if info_count != 1 {
        return Err(format!(
            "image.info must appear exactly once (found {})",
            info_count
        ));
    }
    if uses_header_media && !info_is_header {
        return Err(
            "image.info must reference the image header for header-media targets".to_string(),
        );
    }
    for part in &options.selected_parts {
        let part = part.trim();
        let matches = target_parts
            .iter()
            .filter(|target| target_part_matches(target, part))
            .count();
        if matches == 0 {
            return Err(format!(
                "Unknown target partition '{}'; available: {}",
                part,
                target_parts
                    .iter()
                    .map(|meta| meta.name_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if matches > 1 {
            return Err(format!(
                "Ambiguous target partition '{}' ({} matching components)",
                part, matches
            ));
        }
    }
    if selected_count == 0 {
        return Err("No target components selected".to_string());
    }

    let mode = if uses_header_media && selected_count < target_parts.len() {
        if options.force_upgrade {
            return Err(
                "Linux partition selection cannot be combined with force upgrade".to_string(),
            );
        }
        UPG_MODE_PARTITION_UPGRADE
    } else {
        upg_mode(options)
    };
    Ok(BurnPlan {
        components,
        mode,
        total_bytes: total,
        uses_header_media,
    })
}

pub fn format_plan_lines(plan: &BurnPlan) -> Vec<String> {
    let mut lines = vec!["Burn plan:".to_string()];
    for component in &plan.components {
        lines.push(format!(
            "  {}: {} partition={} media={} size={} crc=0x{:08x} selected={}",
            component.kind,
            component.name,
            component.partition,
            component.media,
            component.size,
            component.crc,
            component.selected
        ));
    }
    lines.push(format!("  upgrade mode: 0x{:02x}", plan.mode));
    lines
}

pub fn validate_erase_plan(plan: &BurnPlan, erase_all: bool) -> Result<(), String> {
    if erase_all && plan.mode == UPG_MODE_PARTITION_UPGRADE {
        return Err("Partition upgrade cannot be combined with full-chip erase".to_string());
    }
    Ok(())
}

fn emit(callback: &mut Option<&mut BurnCallback<'_>>, event: BurnEvent) {
    if let Some(callback) = callback.as_deref_mut() {
        callback(event);
    }
}

/// Check `data` against the 4-byte LE `pattern` repeated from `base_addr`.
/// Reports the first mismatching word address on failure.
fn verify_pattern(base_addr: u32, pattern: u32, data: &[u8]) -> Result<(), String> {
    let expected = pattern.to_le_bytes();
    for (i, chunk) in data.chunks(4).enumerate() {
        for (j, byte) in chunk.iter().enumerate() {
            if *byte != expected[(i * 4 + j) % 4] {
                return Err(format!(
                    "memtest mismatch at {:#x}: expected {:#x}, got {:#x}",
                    base_addr + (i * 4 + j) as u32,
                    pattern,
                    u32::from_le_bytes(padded_word(data, i * 4))
                ));
            }
        }
    }
    Ok(())
}

/// First up-to-4 bytes at `offset` as a u32 (zero-padded tail for reporting).
fn padded_word(data: &[u8], offset: usize) -> [u8; 4] {
    let mut word = [0u8; 4];
    let take = (data.len().saturating_sub(offset)).min(4);
    word[..take].copy_from_slice(&data[offset..offset + take]);
    word
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::cbw_csw::{AicCsw, AIC_UPG_SIGN_UPGR, AIC_USB_SIGN_USBS};
    use crate::transport::UpgTransport;

    struct MockTransport {
        writes: usize,
        reads: usize,
        panic_on_use: bool,
        max_chunk: usize,
        block_size: u32,
        boot_stage: u8,
        reconnects: usize,
        fail_hwinfo_once: bool,
        /// `SET_UPG_CFG` mode bytes observed on the wire (32-byte cfg payload).
        upg_modes: Vec<u8>,
        /// Whether any write payload contained the `reset` shell command.
        saw_reset: bool,
        /// Every payload passed to `write_txn`, in order (cmd header first,
        /// then the command payload), so tests can assert exact wire bytes.
        payloads: Vec<Vec<u8>>,
    }

    impl MockTransport {
        fn ok_csw() -> AicCsw {
            let mut bytes = [0u8; 13];
            bytes[0..4].copy_from_slice(&AIC_USB_SIGN_USBS.to_le_bytes());
            AicCsw::from_bytes(&bytes).unwrap()
        }

        fn ok_resp_header() -> Vec<u8> {
            let mut hdr = vec![0u8; 16];
            hdr[0..4].copy_from_slice(&AIC_UPG_SIGN_UPGR.to_le_bytes());
            hdr[4] = 1;
            hdr[5] = 1;
            hdr[6] = 0; // wildcard command: accepted for any request
            hdr[7] = 0; // status OK
            hdr
        }
    }

    impl UpgTransport for MockTransport {
        fn write_txn(
            &mut self,
            payload: &[u8],
            _policy: CswPolicy,
        ) -> Result<Option<AicCsw>, String> {
            if self.panic_on_use {
                panic!("mock transport must not be touched after cancellation");
            }
            self.writes += 1;
            self.payloads.push(payload.to_vec());
            if payload.len() == 32 && payload[1..] == OFFICIAL_UPG_CFG_RESERVED {
                self.upg_modes.push(payload[0]);
            }
            if payload.windows(5).any(|w| w == b"reset") {
                self.saw_reset = true;
            }
            Ok(Some(Self::ok_csw()))
        }

        fn read_txn(&mut self, read_len: u32, _policy: CswPolicy) -> Result<Vec<u8>, String> {
            if self.panic_on_use {
                panic!("mock transport must not be touched after cancellation");
            }
            self.reads += 1;
            if read_len as usize == 16 {
                let mut header = Self::ok_resp_header();
                let command = self
                    .payloads
                    .iter()
                    .rev()
                    .find(|payload| payload.starts_with(b"UPGC"))
                    .map(|payload| payload[6]);
                let size = match command {
                    Some(CMD_GET_STORAGE_MEDIA) => STORAGE_MEDIA_SIZE as u32,
                    Some(CMD_GET_STORAGE_GEOME) => STORAGE_GEOMETRY_SIZE as u32,
                    Some(CMD_GET_PARTITION_TABLE) => 128,
                    _ => 0,
                };
                header[8..12].copy_from_slice(&size.to_le_bytes());
                return Ok(header);
            }
            if read_len == STORAGE_MEDIA_SIZE as u32 {
                return Ok(StorageMedia::new("spi-nand", 0).to_bytes());
            }
            if read_len == 128
                && self.payloads.iter().any(|payload| {
                    payload.starts_with(b"UPGC") && payload.get(6) == Some(&CMD_GET_PARTITION_TABLE)
                })
            {
                let mut data = vec![0; 128];
                data[..9].copy_from_slice(b"128k(env)");
                return Ok(data);
            }
            if read_len == 104 {
                if std::mem::take(&mut self.fail_hwinfo_once) {
                    return Err("simulated HWINFO timeout".into());
                }
                let mut hwinfo = vec![0; 104];
                hwinfo[..8].copy_from_slice(b"HWINFO\0\0");
                hwinfo[38] = 1;
                hwinfo[40] = self.boot_stage;
                return Ok(hwinfo);
            }
            if read_len as usize == 4 {
                let cmd = self.payloads.last().and_then(|payload| payload.get(6));
                let value = match cmd.copied() {
                    Some(CMD_GET_FWC_CRC) => self
                        .payloads
                        .iter()
                        .rev()
                        .find_map(|payload| {
                            FwcMeta::from_bytes(payload).filter(|meta| meta.magic_str() == "META")
                        })
                        .unwrap()
                        .crc_val(),
                    Some(CMD_GET_FWC_BURN_RESULT | CMD_GET_FWC_RUN_RESULT) => 0,
                    _ => self.block_size,
                };
                return Ok(value.to_le_bytes().to_vec());
            }
            Ok(vec![0u8; read_len as usize])
        }

        fn reconnect(&mut self, _timeout: Duration) -> Result<(), String> {
            self.reconnects += 1;
            Ok(())
        }

        fn transport_name(&self) -> &'static str {
            "mock"
        }

        fn max_write_chunk(&self, _block_size: u32) -> usize {
            self.max_chunk
        }
    }

    fn make_meta(name: &str, partition: &str, offset: u32, size: u32, crc: u32) -> FwcMeta {
        let mut bytes = vec![0u8; 512];
        bytes[0..4].copy_from_slice(b"META");
        bytes[8..8 + name.len().min(64)].copy_from_slice(&name.as_bytes()[..name.len().min(64)]);
        bytes[72..72 + partition.len().min(64)]
            .copy_from_slice(&partition.as_bytes()[..partition.len().min(64)]);
        let media = if name.starts_with("image.target.") {
            "spi-nand"
        } else {
            "ram"
        };
        bytes[112..112 + media.len()].copy_from_slice(media.as_bytes());
        bytes[136..140].copy_from_slice(&offset.to_le_bytes());
        bytes[140..144].copy_from_slice(&size.to_le_bytes());
        bytes[144..148].copy_from_slice(&crc.to_le_bytes());
        FwcMeta::from_bytes(&bytes).unwrap()
    }

    #[test]
    fn is_cancelled_reflects_flag() {
        let plain = BurnOptions::default();
        assert!(!is_cancelled(&plain));
        let flag = Arc::new(AtomicBool::new(false));
        let armed = BurnOptions {
            cancel: Some(flag.clone()),
            ..Default::default()
        };
        assert!(!is_cancelled(&armed));
        flag.store(true, Ordering::SeqCst);
        assert!(is_cancelled(&armed));
    }

    #[test]
    fn pre_cancelled_burn_does_not_touch_transport() {
        let img = vec![0xABu8; 4096];
        let crc = crc32fast::hash(&img[0..2048]);
        let info_crc = crc32fast::hash(&img[2048..4096]);
        let metas = vec![
            make_meta("image.target.os", "os", 0, 2048, crc),
            make_meta("image.info", "", 2048, 2048, info_crc),
        ];
        let flag = Arc::new(AtomicBool::new(true));
        let options = BurnOptions {
            selected_parts: vec!["os".to_string()],
            reset_after_burn: false,
            burn_timeout: Duration::from_secs(5),
            cancel: Some(flag),
            force_upgrade: false,
            partition_upgrade: false,
            no_updater: false,
        };
        let mut dev = UpgDevice::new(MockTransport {
            writes: 0,
            reads: 0,
            panic_on_use: true,
            max_chunk: 512,
            block_size: 512,
            boot_stage: 0,
            reconnects: 0,
            fail_hwinfo_once: false,
            upg_modes: Vec::new(),
            saw_reset: false,
            payloads: Vec::new(),
        });
        let mut events = Vec::new();
        let mut cb = |e: BurnEvent| events.push(format!("{:?}", e));
        let err = dev
            .burn_image_with_options(&img, &metas, &options, Some(&mut cb))
            .expect_err("pre-cancelled burn must fail");
        assert!(err.contains("cancelled"), "unexpected error: {}", err);
    }

    #[test]
    fn cancel_mid_chunk_aborts_burn() {
        let img = vec![0xABu8; 4096];
        let crc = crc32fast::hash(&img[0..2048]);
        let info_crc = crc32fast::hash(&img[2048..4096]);
        let metas = vec![
            make_meta("image.target.os", "os", 0, 2048, crc),
            make_meta("image.info", "", 2048, 2048, info_crc),
        ];
        let flag = Arc::new(AtomicBool::new(false));
        let options = BurnOptions {
            selected_parts: vec!["os".to_string()],
            reset_after_burn: false,
            burn_timeout: Duration::from_secs(5),
            cancel: Some(flag.clone()),
            force_upgrade: false,
            partition_upgrade: false,
            no_updater: false,
        };
        let mut dev = UpgDevice::new(MockTransport {
            writes: 0,
            reads: 0,
            panic_on_use: false,
            max_chunk: 512,
            block_size: 512,
            boot_stage: 0,
            reconnects: 0,
            fail_hwinfo_once: false,
            upg_modes: Vec::new(),
            saw_reset: false,
            payloads: Vec::new(),
        });
        let mut progress_events = 0usize;
        let mut cb = |event: BurnEvent| {
            if matches!(event, BurnEvent::ComponentProgress { .. }) {
                progress_events += 1;
                if progress_events >= 1 {
                    flag.store(true, Ordering::SeqCst);
                }
            }
        };
        let err = dev
            .burn_image_with_options(&img, &metas, &options, Some(&mut cb))
            .expect_err("mid-burn cancel must fail");
        assert!(err.contains("cancelled"), "unexpected error: {}", err);
        assert!(
            dev.transport_mut().writes >= 1,
            "expected at least one chunk before cancel"
        );
    }

    #[test]
    fn upg_mode_selects_force_upgrade_byte() {
        assert_eq!(
            upg_mode(&BurnOptions::default()),
            UPG_MODE_FULL_DISK_UPGRADE
        );
        let force = BurnOptions {
            force_upgrade: true,
            partition_upgrade: false,
            no_updater: false,
            ..Default::default()
        };
        assert_eq!(upg_mode(&force), UPG_MODE_BURN_IMG_FORCE);
    }

    #[test]
    fn default_burn_uses_full_disk_mode_and_resets() {
        let img = vec![0xABu8; 2048];
        let crc = crc32fast::hash(&img[0..1024]);
        let info_crc = crc32fast::hash(&img[1024..2048]);
        let metas = vec![
            make_meta("image.target.os", "os", 0, 1024, crc),
            make_meta("image.info", "", 1024, 1024, info_crc),
        ];
        let options = BurnOptions {
            selected_parts: vec!["os".to_string()],
            reset_after_burn: true,
            burn_timeout: Duration::from_secs(5),
            cancel: None,
            force_upgrade: false,
            partition_upgrade: false,
            no_updater: false,
        };
        let mut dev = UpgDevice::new(MockTransport {
            writes: 0,
            reads: 0,
            panic_on_use: false,
            max_chunk: 4096,
            block_size: 512,
            boot_stage: 0,
            reconnects: 0,
            fail_hwinfo_once: false,
            upg_modes: Vec::new(),
            saw_reset: false,
            payloads: Vec::new(),
        });
        dev.burn_image_with_options(&img, &metas, &options, None)
            .expect("mock burn must succeed");
        assert_eq!(
            dev.transport_mut().upg_modes,
            vec![UPG_MODE_FULL_DISK_UPGRADE]
        );
        assert!(
            dev.transport_mut().saw_reset,
            "default burn must reset the device"
        );
    }

    #[test]
    fn force_upgrade_uses_force_mode_and_skips_reset() {
        let img = vec![0xABu8; 2048];
        let crc = crc32fast::hash(&img[0..1024]);
        let info_crc = crc32fast::hash(&img[1024..2048]);
        let metas = vec![
            make_meta("image.target.os", "os", 0, 1024, crc),
            make_meta("image.info", "", 1024, 1024, info_crc),
        ];
        // Even with reset_after_burn=true, force upgrade wins (mutually exclusive).
        let options = BurnOptions {
            selected_parts: vec!["os".to_string()],
            reset_after_burn: true,
            burn_timeout: Duration::from_secs(5),
            cancel: None,
            force_upgrade: true,
            partition_upgrade: false,
            no_updater: false,
        };
        let mut dev = UpgDevice::new(MockTransport {
            writes: 0,
            reads: 0,
            panic_on_use: false,
            max_chunk: 4096,
            block_size: 512,
            boot_stage: 0,
            reconnects: 0,
            fail_hwinfo_once: false,
            upg_modes: Vec::new(),
            saw_reset: false,
            payloads: Vec::new(),
        });
        let mut logs = Vec::new();
        let mut cb = |e: BurnEvent| {
            if let BurnEvent::Log(line) = e {
                logs.push(line);
            }
        };
        dev.burn_image_with_options(&img, &metas, &options, Some(&mut cb))
            .expect("mock force burn must succeed");
        assert_eq!(dev.transport_mut().upg_modes, vec![UPG_MODE_BURN_IMG_FORCE]);
        assert!(
            !dev.transport_mut().saw_reset,
            "force upgrade must skip the post-burn reset"
        );
        assert!(
            logs.iter().any(|l| l.contains("skipping reset")),
            "expected a skipping-reset note, got: {:?}",
            logs
        );
    }

    fn mock_device() -> UpgDevice<MockTransport> {
        UpgDevice::new(MockTransport {
            writes: 0,
            reads: 0,
            panic_on_use: false,
            max_chunk: 4096,
            block_size: 512,
            boot_stage: 0,
            reconnects: 0,
            fail_hwinfo_once: false,
            upg_modes: Vec::new(),
            saw_reset: false,
            payloads: Vec::new(),
        })
    }

    #[test]
    fn write_memory_sends_addr_len_data() {
        let mut dev = mock_device();
        dev.write_memory(0x41000000, &[0xAA, 0xBB]).unwrap();
        // writes[0] = 16-byte cmd header, writes[1] = command payload.
        assert_eq!(dev.transport_mut().payloads.len(), 2);
        assert_eq!(
            dev.transport_mut().payloads[1],
            vec![0x00, 0x00, 0x00, 0x41, 0x02, 0x00, 0x00, 0x00, 0xAA, 0xBB]
        );
    }

    #[test]
    fn read_memory_sends_addr_len_and_returns_len_bytes() {
        // NOTE: len 0x10 would collide with the mock's 16-byte RESP-header
        // special case; 0x20 exercises the generic zero-fill path.
        let mut dev = mock_device();
        let data = dev.read_memory(0x40000000, 0x20).unwrap();
        assert_eq!(data, vec![0u8; 0x20]);
        assert_eq!(
            dev.transport_mut().payloads[1],
            vec![0x00, 0x00, 0x00, 0x40, 0x20, 0x00, 0x00, 0x00]
        );
    }

    #[test]
    fn exec_address_sends_four_byte_addr() {
        let mut dev = mock_device();
        dev.exec_address(0x41000100).unwrap();
        assert_eq!(
            dev.transport_mut().payloads[1],
            vec![0x00, 0x01, 0x00, 0x41]
        );
    }

    #[test]
    fn run_shell_rejects_overlong_commands() {
        let mut dev = mock_device();
        assert!(dev.run_shell(&"x".repeat(128)).is_err());
        // Rejected before touching the transport.
        assert!(dev.transport_mut().payloads.is_empty());
    }

    #[test]
    fn storage_geometry_and_erase_wire_shapes() {
        let mut dev = mock_device();
        let media = StorageMedia::new("spi-nand", 0);
        let geo = dev.get_storage_geometry(&media).unwrap();
        assert_eq!(geo.total_size, 0);
        let payloads = &dev.transport_mut().payloads;
        assert_eq!(payloads.len(), 2);
        assert_eq!(payloads[1].len(), STORAGE_MEDIA_SIZE);
        assert_eq!(&payloads[1][..9], b"spi-nand\0");

        let mut dev = mock_device();
        dev.erase_storage(&StorageEraseArgs {
            media: StorageMedia::new("spi-nand", 0),
            start: 0,
            size: 0x0800_0000,
            flag: 0,
        })
        .unwrap();
        let payloads = &dev.transport_mut().payloads;
        assert_eq!(payloads.len(), 2);
        assert_eq!(payloads[1].len(), STORAGE_ERASE_ARGS_SIZE);
        assert_eq!(
            u64::from_le_bytes(payloads[1][80..88].try_into().unwrap()),
            0x0800_0000
        );
    }

    #[test]
    fn list_storage_media_parses_68_byte_chunks() {
        let mut dev = mock_device();
        let nand = StorageMedia::new("spi-nand", 0);
        assert_eq!(dev.list_storage_media().unwrap(), vec![nand.clone()]);
        assert_eq!(dev.read_partition_table(&nand).unwrap(), "128k(env)");
    }

    /// Fake transport backed by real RAM: applies WRITE payloads to a map
    /// and answers READs from it, with correct RESP `data_length`, so
    /// fill/memtest logic is verified for real instead of against zeros.
    struct RamTransport {
        mem: std::collections::HashMap<u32, u8>,
        /// When true, WRITE data is dropped (reads return prior content),
        /// exercising the memtest mismatch path.
        corrupt_writes: bool,
        pending_cmd: u8,
        pending_read: Option<(u32, u32)>,
    }

    impl RamTransport {
        fn resp_header(cmd: u8, data_len: u32) -> Vec<u8> {
            let mut hdr = vec![0u8; 16];
            hdr[0..4].copy_from_slice(&AIC_UPG_SIGN_UPGR.to_le_bytes());
            hdr[4] = 1;
            hdr[5] = 1;
            hdr[6] = cmd;
            hdr[7] = 0;
            hdr[8..12].copy_from_slice(&data_len.to_le_bytes());
            hdr
        }
    }

    impl UpgTransport for RamTransport {
        fn write_txn(
            &mut self,
            payload: &[u8],
            _policy: CswPolicy,
        ) -> Result<Option<AicCsw>, String> {
            if payload.len() == 16 && payload[0..4] == AIC_UPG_SIGN_UPGC.to_le_bytes() {
                // Command header (magic "UPGC"): record the command, the
                // next write is its payload even when also 16 bytes long
                // (e.g. an 8-byte WRITE of 8 data bytes).
                self.pending_cmd = payload[6];
                self.pending_read = None;
                return Ok(Some(MockTransport::ok_csw()));
            }
            match self.pending_cmd {
                CMD_WRITE => {
                    let addr = u32::from_le_bytes(payload[0..4].try_into().unwrap());
                    let len = u32::from_le_bytes(payload[4..8].try_into().unwrap()) as usize;
                    if !self.corrupt_writes {
                        for (i, byte) in payload[8..8 + len].iter().enumerate() {
                            self.mem.insert(addr + i as u32, *byte);
                        }
                    }
                }
                CMD_READ => {
                    let addr = u32::from_le_bytes(payload[0..4].try_into().unwrap());
                    let len = u32::from_le_bytes(payload[4..8].try_into().unwrap());
                    self.pending_read = Some((addr, len));
                }
                _ => {}
            }
            self.pending_cmd = 0;
            Ok(Some(MockTransport::ok_csw()))
        }

        fn read_txn(&mut self, read_len: u32, _policy: CswPolicy) -> Result<Vec<u8>, String> {
            if read_len as usize == 16 {
                let data_len = self.pending_read.map(|(_, len)| len).unwrap_or(0);
                return Ok(Self::resp_header(self.pending_cmd, data_len));
            }
            if let Some((addr, len)) = self.pending_read.take() {
                assert_eq!(len, read_len, "device answers exactly the READ length");
                return Ok((0..len)
                    .map(|i| self.mem.get(&(addr + i)).copied().unwrap_or(0))
                    .collect());
            }
            Ok(vec![0u8; read_len as usize])
        }

        fn reconnect(&mut self, _timeout: Duration) -> Result<(), String> {
            Ok(())
        }

        fn transport_name(&self) -> &'static str {
            "ram-fake"
        }

        fn max_write_chunk(&self, _block_size: u32) -> usize {
            usize::MAX
        }
    }

    #[test]
    fn ram_fake_round_trips_write_then_read() {
        let mut dev = UpgDevice::new(RamTransport {
            mem: std::collections::HashMap::new(),
            corrupt_writes: false,
            pending_cmd: 0,
            pending_read: None,
        });
        dev.write_memory(0x4000_0000, &[1, 2, 3, 4, 5]).unwrap();
        assert_eq!(
            dev.read_memory(0x4000_0000, 5).unwrap(),
            vec![1, 2, 3, 4, 5]
        );
        // Untouched regions read back as zeros.
        assert_eq!(dev.read_memory(0x5000_0000, 4).unwrap(), vec![0, 0, 0, 0]);
    }

    #[test]
    fn fill_memory_writes_repeating_byte() {
        let mut dev = UpgDevice::new(RamTransport {
            mem: std::collections::HashMap::new(),
            corrupt_writes: false,
            pending_cmd: 0,
            pending_read: None,
        });
        dev.fill_memory(0x4000_0000, 10, 0xAB).unwrap();
        assert_eq!(dev.read_memory(0x4000_0000, 10).unwrap(), vec![0xAB; 10]);
        assert!(dev.fill_memory(0x4000_0000, 0, 1).is_err());
        assert!(dev.fill_memory(u32::MAX, 16, 1).is_err());
    }

    #[test]
    fn memtest_passes_and_restores_original() {
        let mut mem = std::collections::HashMap::new();
        mem.insert(0x4000_0000, 0xAB);
        mem.insert(0x4000_0001, 0xCD);
        let mut dev = UpgDevice::new(RamTransport {
            mem,
            corrupt_writes: false,
            pending_cmd: 0,
            pending_read: None,
        });
        dev.memtest_memory(0x4000_0000, 8, 1).unwrap();
        // Original content restored after the pattern loop.
        assert_eq!(
            dev.read_memory(0x4000_0000, 8).unwrap(),
            vec![0xAB, 0xCD, 0, 0, 0, 0, 0, 0]
        );
        assert!(dev.memtest_memory(0x4000_0000, 8, 0).is_err());
        assert!(dev.memtest_memory(0x4000_0000, 0, 1).is_err());
    }

    #[test]
    fn memtest_reports_first_mismatch_address() {
        let mut dev = UpgDevice::new(RamTransport {
            mem: std::collections::HashMap::new(),
            corrupt_writes: true, // writes dropped: read-back never matches
            pending_cmd: 0,
            pending_read: None,
        });
        let err = dev.memtest_memory(0x4000_0000, 8, 1).unwrap_err();
        assert!(
            err.contains("0x40000000"),
            "mismatch must name the address, got: {}",
            err
        );
    }

    #[test]
    fn partition_upgrade_selects_mode() {
        let opts = BurnOptions {
            partition_upgrade: true,
            ..Default::default()
        };
        assert_eq!(upg_mode(&opts), UPG_MODE_PARTITION_UPGRADE);
        assert_eq!(upg_mode_name(&opts), "partition upgrade mode");
        assert_eq!(
            upg_mode(&BurnOptions::default()),
            UPG_MODE_FULL_DISK_UPGRADE
        );
    }

    fn plan_image_parts() -> (Vec<u8>, Vec<FwcMeta>) {
        let img = vec![0xABu8; 4 * 512];
        let names = [
            ("image.updater.ddr", ""),
            ("image.info", ""),
            ("image.target.spl", "spl"),
            ("image.target.os", "os"),
        ];
        let metas = names
            .iter()
            .enumerate()
            .map(|(index, (name, partition))| {
                let offset = (index * 512) as u32;
                let crc = crc32fast::hash(&img[(index * 512)..(index * 512 + 512)]);
                make_meta(name, partition, offset, 512, crc)
            })
            .collect();
        (img, metas)
    }

    #[test]
    fn linux_plan_inherits_header_media_and_selects_component_aliases() {
        let header_size = crate::image::parser::FW_HEADER_SIZE;
        let mut img = vec![0; header_size + 9];
        img[..6].copy_from_slice(b"AIC.FW");
        img[200..208].copy_from_slice(b"spi-nand");
        let info = make_meta(
            "image.info",
            "",
            0,
            header_size as u32,
            crc32fast::hash(&img[..header_size]),
        );
        let mut metas = vec![info];
        for (index, (name, partition)) in [
            ("image.target.spl", "spl"),
            ("image.target.env", "env;env_r"),
            ("image.target.rootfs", "ubiroot:rootfs"),
        ]
        .into_iter()
        .enumerate()
        {
            let offset = header_size + index * 3;
            let mut meta = make_meta(
                name,
                partition,
                offset as u32,
                3,
                crc32fast::hash(&img[offset..offset + 3]),
            );
            meta.bytes[112..136].fill(0);
            metas.push(meta);
        }
        let options = BurnOptions {
            selected_parts: default_burn_parts(&metas),
            ..Default::default()
        };
        let full = plan_burn(&img, &metas, &options).unwrap();
        assert_eq!(full.mode, UPG_MODE_FULL_DISK_UPGRADE);
        assert!(full.uses_header_media);
        assert_eq!(full.total_bytes, img.len());
        assert!(full.components[1..]
            .iter()
            .all(|entry| entry.selected && entry.media == "spi-nand"));
        assert_eq!(full.components[2].partition, "env;env_r");
        for alias in ["rootfs", "image.target.rootfs", "ubiroot:rootfs"] {
            let options = BurnOptions {
                selected_parts: vec![alias.to_string()],
                ..Default::default()
            };
            let partial = plan_burn(&img, &metas, &options).unwrap();
            assert_eq!(partial.mode, UPG_MODE_PARTITION_UPGRADE);
            assert_eq!(partial.total_bytes, header_size + 3);
            assert!(partial.components[3].selected);
        }
        metas[1].bytes[112..115].copy_from_slice(b"ram");
        assert!(plan_burn(&img, &metas, &options)
            .unwrap_err()
            .contains("target has no storage media"));
    }

    #[test]
    fn linux_component_preserves_meta_and_checks_device_results_after_aligned_write() {
        let img = [0x11, 0x22, 0x33];
        let mut meta = make_meta("image.target.env", "env;env_r", 0, 3, crc32fast::hash(&img));
        meta.bytes[112..136].fill(0);
        let component = FirmwareComponent {
            meta: &meta,
            kind: ComponentKind::Target,
            selected: true,
        };
        let mut dev = mock_device();
        let mut sent = 0;
        dev.send_component(
            &img,
            &BurnOptions::default(),
            &component,
            false,
            true,
            &mut sent,
            img.len(),
            &mut None,
        )
        .unwrap();
        assert_eq!(sent, img.len());
        let writes = &dev.transport_mut().payloads;
        assert_eq!(writes[1], meta.to_bytes());
        assert_eq!(writes[3], CmdHeader::new(CMD_SEND_FWC_DATA, 3).to_bytes());
        assert_eq!(writes[4].len(), 512);
        assert_eq!(writes[4][..3], img);
        assert!(writes[4][3..].iter().all(|&byte| byte == 0));
        assert_eq!(writes[5], CmdHeader::new(CMD_GET_FWC_CRC, 0).to_bytes());
        assert_eq!(
            writes[6],
            CmdHeader::new(CMD_GET_FWC_BURN_RESULT, 0).to_bytes()
        );
        assert_eq!(
            writes[7],
            CmdHeader::new(CMD_GET_FWC_RUN_RESULT, 0).to_bytes()
        );
    }

    #[test]
    fn linux_nand_sends_separate_usb_transactions_at_the_gadget_limit() {
        for (name, partition, attrs, block_size, size, expected) in [
            (
                "spl",
                "spl",
                "mtd;required",
                2048,
                142_864,
                &[65_536, 65_536, 12_288][..],
            ),
            (
                "rootfs",
                "ubiroot:rootfs",
                "ubi;required",
                126_976,
                126_976 + 1,
                &[65_536, 61_441][..],
            ),
        ] {
            let img = vec![0xab; size];
            let mut meta = make_meta(
                &format!("image.target.{name}"),
                partition,
                0,
                size as u32,
                crc32fast::hash(&img),
            );
            meta.bytes[112..136].fill(0);
            meta.bytes[152..152 + attrs.len()].copy_from_slice(attrs.as_bytes());
            let component = FirmwareComponent {
                meta: &meta,
                kind: ComponentKind::Target,
                selected: true,
            };
            let mut dev = mock_device();
            dev.transport_mut().max_chunk = 65_536;
            dev.transport_mut().block_size = block_size;
            let mut sent = 0;
            dev.send_component(
                &img,
                &BurnOptions::default(),
                &component,
                false,
                true,
                &mut sent,
                size,
                &mut None,
            )
            .unwrap();
            assert_eq!(sent, size);
            let writes = &dev.transport_mut().payloads;
            assert_eq!(
                writes[3],
                CmdHeader::new(CMD_SEND_FWC_DATA, size as u32).to_bytes()
            );
            let packets = &writes[4..writes.len() - 3];
            let lengths: Vec<_> = packets.iter().map(Vec::len).collect();
            assert_eq!(lengths, expected);
            let data = packets.concat();
            assert_eq!(&data[..size], &img);
            assert!(data[size..].iter().all(|&byte| byte == 0));
        }
    }

    #[test]
    fn plan_selects_only_os() {
        let (img, metas) = plan_image_parts();
        let opts = BurnOptions {
            selected_parts: vec!["os".to_string()],
            partition_upgrade: true,
            ..Default::default()
        };
        let plan = plan_burn(&img, &metas, &opts).unwrap();
        assert_eq!(plan.mode, UPG_MODE_PARTITION_UPGRADE);
        let selected: Vec<&str> = plan
            .components
            .iter()
            .filter(|c| c.selected)
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(
            selected,
            vec!["image.updater.ddr", "image.info", "image.target.os"]
        );
        assert_eq!(plan.total_bytes, 3 * 512);
    }

    #[test]
    fn plan_rejects_unknown_partition() {
        let (img, metas) = plan_image_parts();
        let opts = BurnOptions {
            selected_parts: vec!["boot".to_string()],
            ..Default::default()
        };
        let err = plan_burn(&img, &metas, &opts).unwrap_err();
        assert!(err.contains("Unknown target partition"), "{}", err);
    }

    #[test]
    fn plan_rejects_duplicate_selection() {
        let (img, metas) = plan_image_parts();
        let opts = BurnOptions {
            selected_parts: vec!["os".to_string(), "os".to_string()],
            ..Default::default()
        };
        let err = plan_burn(&img, &metas, &opts).unwrap_err();
        assert!(err.contains("Duplicate partition"), "{}", err);
    }

    #[test]
    fn plan_rejects_empty_selection() {
        let (img, metas) = plan_image_parts();
        let opts = BurnOptions {
            selected_parts: vec![],
            ..Default::default()
        };
        let err = plan_burn(&img, &metas, &opts).unwrap_err();
        assert!(err.contains("No target partitions selected"), "{}", err);
    }

    #[test]
    fn plan_rejects_crc_mismatch() {
        let (mut img, metas) = plan_image_parts();
        img[0] ^= 0xFF;
        let opts = BurnOptions {
            selected_parts: vec!["os".to_string()],
            ..Default::default()
        };
        let err = plan_burn(&img, &metas, &opts).unwrap_err();
        assert!(err.contains("CRC mismatch"), "{}", err);
    }

    #[test]
    fn partition_burn_sends_only_os_and_partition_mode() {
        let (img, metas) = plan_image_parts();
        let opts = BurnOptions {
            selected_parts: vec!["os".to_string()],
            partition_upgrade: true,
            reset_after_burn: false,
            ..Default::default()
        };
        let mut dev = mock_device();
        let mut started = Vec::new();
        let mut cb = |event: BurnEvent| {
            if let BurnEvent::ComponentStarted { name, .. } = event {
                started.push(name);
            }
        };
        dev.burn_image_with_options(&img, &metas, &opts, Some(&mut cb))
            .expect("partition burn must succeed");
        assert_eq!(
            dev.transport_mut().upg_modes,
            vec![UPG_MODE_PARTITION_UPGRADE]
        );
        assert_eq!(
            started,
            vec![
                "image.updater.ddr".to_string(),
                "image.info".to_string(),
                "image.target.os".to_string()
            ]
        );
        assert!(!dev.transport_mut().saw_reset);
    }

    #[test]
    fn no_updater_skips_updater_components() {
        let header_size = crate::image::parser::FW_HEADER_SIZE;
        let mut img = vec![0u8; header_size + 4 * 512];
        img[..6].copy_from_slice(b"AIC.FW");
        img[200..208].copy_from_slice(b"spi-nand");
        let metas = [
            ("image.info", "", 0, header_size),
            ("image.updater.ddr", "", header_size, 512),
            ("image.updater.spl", "", header_size + 512, 512),
            ("image.updater.uboot", "", header_size + 1024, 512),
            (
                "image.target.rootfs",
                "ubiroot:rootfs",
                header_size + 1536,
                512,
            ),
        ]
        .map(|(name, partition, offset, size)| {
            let mut meta = make_meta(
                name,
                partition,
                offset as u32,
                size as u32,
                crc32fast::hash(&img[offset..offset + size]),
            );
            meta.bytes[112..136].fill(0);
            meta
        });
        let opts = BurnOptions {
            selected_parts: vec!["ubiroot:rootfs".to_string()],
            partition_upgrade: true,
            no_updater: true,
            reset_after_burn: false,
            ..Default::default()
        };
        let mut dev = mock_device();
        dev.transport_mut().boot_stage = 1;
        let mut started = Vec::new();
        let mut cb = |event: BurnEvent| {
            if let BurnEvent::ComponentStarted { name, .. } = event {
                started.push(name);
            }
        };
        dev.burn_image_with_options(&img, &metas, &opts, Some(&mut cb))
            .expect("no-updater burn must succeed");
        assert_eq!(
            started,
            vec!["image.info".to_string(), "image.target.rootfs".to_string()]
        );
        assert_eq!(
            dev.transport_mut().upg_modes,
            vec![UPG_MODE_PARTITION_UPGRADE]
        );
        assert_eq!(dev.transport_mut().reconnects, 0);
    }

    #[test]
    fn failed_bootloader_probe_leaves_a_fresh_attempt_possible() {
        let (img, metas) = plan_image_parts();
        let options = BurnOptions {
            selected_parts: vec!["os".into()],
            partition_upgrade: true,
            no_updater: true,
            reset_after_burn: false,
            ..Default::default()
        };
        let mut dev = mock_device();
        dev.transport_mut().fail_hwinfo_once = true;
        dev.transport_mut().boot_stage = 1;
        let err = dev
            .burn_image_with_options(&img, &metas, &options, None)
            .unwrap_err();
        assert!(err.contains("HWINFO probe failed: simulated HWINFO timeout"));
        assert!(dev.transport_mut().upg_modes.is_empty());
        dev.burn_image_with_options(&img, &metas, &options, None)
            .unwrap();
        assert_eq!(dev.transport_mut().upg_modes, [UPG_MODE_PARTITION_UPGRADE]);
    }

    #[test]
    fn stage_mismatch_stops_before_config_or_components() {
        let (img, metas) = plan_image_parts();
        let options = BurnOptions {
            selected_parts: vec!["os".into()],
            partition_upgrade: true,
            no_updater: true,
            ..Default::default()
        };
        for stage in [0, 2, u8::MAX] {
            let mut dev = mock_device();
            dev.transport_mut().boot_stage = stage;
            let err = dev
                .burn_image_with_options(&img, &metas, &options, None)
                .unwrap_err();
            assert!(err.contains(&format!("got Boot stage={stage}")));
            assert_eq!(dev.transport_mut().writes, 1);
            assert!(dev.transport_mut().upg_modes.is_empty());
        }
        let mut dev = mock_device();
        assert!(dev.verify_upgrade_stage(false).is_ok());
        dev.transport_mut().boot_stage = 1;
        assert!(dev.verify_upgrade_stage(false).is_err());
        let plan = plan_burn(&img, &metas, &options).unwrap();
        assert!(validate_erase_plan(&plan, true).is_err());
    }
}
