//! Convert a production AIC.FW container into a raw flash image.
//!
//! A board ships a production AIC.FW container built from a Luban-Lite board
//! config (`image_cfg.json`). Emulators and raw flash programmers need the
//! *burner* view of that image: a flat flash dump with every component at its
//! partition offset, erased (`0xFF`) padding, a NAND page table in front of
//! the SPL and, for SPI NAND, erased spare bytes after every page.
//!
//! The board config (`image_cfg.json`) is passed explicitly. The flash size,
//! NAND page/block/OOB geometry, partitions and target list all come from that
//! config, so the same conversion serves every board in the SDK. This module
//! implements it without invoking the SDK's Python packer; the wire layouts
//! are documented by Luban-Lite's `tools/scripts/mk_image.py` and consumed by
//! its bootloader (`boot_res_nand.c`, `nand_fwc_spl.c`).
//!
//! The conversion is deliberately strict: the container must match the board
//! config's platform, product, medium and NAND geometry, every component must
//! match the partition table and carry a matching CRC32, and the result must
//! be exactly the board's flash size.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::de::{MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::{json, Number, Value};

/// Size of one FWC META slot in the AIC.FW container.
const META_SIZE: u64 = 512;
/// Serialized size of `struct artinchip_fwc_meta`.
const META_RECORD_SIZE: usize = 280;
/// Used bytes of `struct artinchip_fw_hdr` (the rest of the 2 KiB is padding).
const HEADER_RECORD_SIZE: usize = 348;
/// Component data alignment inside the production container.
const DATA_ALIGNED_SIZE: u64 = 2048;
/// `struct nand_page_table` holds this many 20-byte entries.
const PAGE_TABLE_MAX_ENTRY: usize = 101;
/// Upper bound for a production container (the SDK's `BIN_FILE_MAX_SIZE`).
const MAX_CONTAINER_SIZE: u64 = 300 * 1024 * 1024;

/// Flash medium of the target board.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FlashMedia {
    Nand,
    Nor,
}

impl FlashMedia {
    /// Both media in CLI/GUI display order.
    pub const ALL: [Self; 2] = [Self::Nand, Self::Nor];

    /// Lower-case identifier used by the CLI and configuration files.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Nand => "nand",
            Self::Nor => "nor",
        }
    }

    /// `media_type` string stored in the container header and META records.
    pub fn media_type(self) -> &'static str {
        match self {
            Self::Nand => "spi-nand",
            Self::Nor => "spi-nor",
        }
    }

    /// Map a container `media_type` string to a raw-image medium.
    pub fn from_media_type(text: &str) -> Option<Self> {
        match text {
            "spi-nand" => Some(Self::Nand),
            "spi-nor" => Some(Self::Nor),
            _ => None,
        }
    }

    /// Upper-case label used in messages (`NAND`, `NOR`).
    pub fn upper(self) -> &'static str {
        match self {
            Self::Nand => "NAND",
            Self::Nor => "NOR",
        }
    }
}

impl std::str::FromStr for FlashMedia {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if text.eq_ignore_ascii_case("nand") {
            Ok(Self::Nand)
        } else if text.eq_ignore_ascii_case("nor") {
            Ok(Self::Nor)
        } else {
            Err(format!(
                "unknown flash medium '{text}' (expected nand or nor)"
            ))
        }
    }
}

/// Failure from [`convert`].
#[derive(Debug)]
pub enum RawImageError {
    /// The arguments, board config or production image are not valid.
    Invalid(String),
    /// A file could not be read or written.
    Io { path: PathBuf, source: io::Error },
}

impl RawImageError {
    fn invalid(message: impl Into<String>) -> Self {
        Self::Invalid(message.into())
    }

    fn io(path: impl AsRef<Path>, source: io::Error) -> Self {
        Self::Io {
            path: path.as_ref().to_path_buf(),
            source,
        }
    }

    /// True when the input is at fault, as opposed to a local I/O failure.
    /// The CLI maps this to its invalid-image exit code.
    pub fn is_invalid(&self) -> bool {
        matches!(self, Self::Invalid(_))
    }
}

impl fmt::Display for RawImageError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(message) => formatter.write_str(message),
            Self::Io { path, source } => {
                write!(formatter, "Error accessing '{}': {source}", path.display())
            }
        }
    }
}

impl std::error::Error for RawImageError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Invalid(_) => None,
        }
    }
}

/// Inputs of one conversion.
#[derive(Clone, Copy, Debug)]
pub struct RawImageRequest<'a> {
    /// Board config (`image_cfg.json`) the production image was built from.
    pub config: &'a Path,
    /// Production AIC.FW image built from the same board config.
    pub image: &'a Path,
    /// Raw flash image to create. Must not exist yet.
    pub output: &'a Path,
    /// Expected medium; detected from the container header when `None`.
    pub media: Option<FlashMedia>,
}

/// One component written to the raw flash image.
#[derive(Clone, Debug)]
pub struct RawImageComponent {
    /// Config key, e.g. `spl` (the `image.target.` prefix is stripped).
    pub name: String,
    /// Payload file name from the board config.
    pub file: String,
    /// Partition name from the board config.
    pub partition: String,
    /// Byte offset of the payload in the flash image.
    pub flash_offset: u64,
    /// Payload size in bytes.
    pub size: u64,
    /// CRC32 stored in the container META record.
    pub crc: u32,
    /// Partition start offset in flash.
    pub part_offset: u64,
    /// Partition size in bytes.
    pub part_size: u64,
    /// First block touched by the component.
    pub start_block: u32,
    /// Last block reserved by the partition.
    pub last_block: u32,
    /// Blocks occupied by the component (including the SPL page table).
    pub used_blocks: u32,
}

/// Result of a successful conversion.
#[derive(Clone, Debug)]
pub struct RawImageReport {
    pub media: FlashMedia,
    pub platform: String,
    pub product: String,
    pub version: String,
    /// Board config the conversion used.
    pub board_config: String,
    /// Flash bytes before NAND OOB interleaving.
    pub flash_bytes: u64,
    /// Bytes of the file written to the output path.
    pub output_bytes: u64,
    /// NAND page size in bytes; `None` for NOR.
    pub page_size: Option<u64>,
    /// Erased spare bytes appended after every NAND page; `None` for NOR.
    pub oob_size: Option<u64>,
    /// NAND page-table entry count; `None` for NOR.
    pub page_table_entries: Option<u32>,
    pub components: Vec<RawImageComponent>,
    /// Optional targets absent from the production image.
    pub skipped: Vec<String>,
    /// Non-fatal reservations from the SDK packer rules.
    pub warnings: Vec<String>,
}

impl RawImageReport {
    /// JSON form used by the CLI `--json` output and the GUI result pane.
    pub fn to_json(&self) -> Value {
        json!({
            "kind": "raw_image",
            "media": self.media.as_str(),
            "platform": self.platform,
            "product": self.product,
            "version": self.version,
            "board_config": self.board_config,
            "flash_bytes": self.flash_bytes,
            "output_bytes": self.output_bytes,
            "page_size": self.page_size,
            "oob_bytes": self.oob_size,
            "page_table_entries": self.page_table_entries,
            "components": self.components.iter().map(|component| json!({
                "name": component.name,
                "file": component.file,
                "partition": component.partition,
                "flash_offset": component.flash_offset,
                "size": component.size,
                "crc": component.crc,
                "part_offset": component.part_offset,
                "part_size": component.part_size,
                "start_block": component.start_block,
                "last_block": component.last_block,
                "used_blocks": component.used_blocks,
            })).collect::<Vec<_>>(),
            "skipped": self.skipped,
            "warnings": self.warnings,
        })
    }

    /// Human-readable summary used by the CLI and the GUI log pane.
    pub fn format_text(&self) -> String {
        let mut text = format!(
            "Raw image {}: {} {} v{}\n  board config: {}\n  {} flash bytes, {} output bytes\n",
            self.media.upper(),
            self.platform,
            self.product,
            self.version,
            self.board_config,
            self.flash_bytes,
            self.output_bytes
        );
        if let (Some(page_size), Some(oob_size)) = (self.page_size, self.oob_size) {
            text.push_str(&format!(
                "  NAND page {page_size} bytes, OOB {oob_size} bytes\n"
            ));
        }
        if let Some(entries) = self.page_table_entries {
            text.push_str(&format!("  NAND page table entries: {entries}\n"));
        }
        for component in &self.components {
            text.push_str(&format!(
                "  {:<8} {} at 0x{:x} ({} bytes, crc 0x{:08x}, blocks {}..{})\n",
                component.name,
                component.partition,
                component.flash_offset,
                component.size,
                component.crc,
                component.start_block,
                component.last_block,
            ));
        }
        for name in &self.skipped {
            text.push_str(&format!("  skipped optional target: {name}\n"));
        }
        for warning in &self.warnings {
            text.push_str(&format!("  warning: {warning}\n"));
        }
        text
    }
}

/// Convert a production AIC.FW image into a raw flash image.
///
/// The board config is resolved from the container header, from an explicit
/// `image_cfg.json`, or from the SDK checkout. The output path must not exist.
/// The image is written to a temporary file beside it and renamed into place
/// only after the complete result (including NAND OOB bytes) has been produced.
pub fn convert(request: &RawImageRequest<'_>) -> Result<RawImageReport, RawImageError> {
    if request.output.exists() {
        return Err(RawImageError::invalid(format!(
            "output already exists: {}",
            request.output.display()
        )));
    }
    let mut source =
        File::open(request.image).map_err(|error| RawImageError::io(request.image, error))?;
    let length = source
        .metadata()
        .map_err(|error| RawImageError::io(request.image, error))?
        .len();
    let plan = Plan::build(request, length, &mut source)?;

    let parent = request
        .output
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let stem = request
        .output
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "raw".to_string());

    let packed = TempFile::create(parent, &format!(".{stem}."))?;
    let assembly;
    {
        let mut out = OpenOptions::new()
            .read(true)
            .write(true)
            .open(packed.path())
            .map_err(|error| RawImageError::io(packed.path(), error))?;
        out.set_len(0)
            .map_err(|error| RawImageError::io(packed.path(), error))?;
        assembly = assemble(&plan, &mut out, &mut source)?;
        out.sync_all()
            .map_err(|error| RawImageError::io(packed.path(), error))?;
    }

    let output_bytes = if plan.media == FlashMedia::Nand {
        let raw = TempFile::create(parent, &format!(".{stem}.raw."))?;
        let bytes = {
            let mut file = OpenOptions::new()
                .write(true)
                .open(raw.path())
                .map_err(|error| RawImageError::io(raw.path(), error))?;
            let bytes = interleave_oob(
                packed.path(),
                &mut file,
                request.output,
                plan.page_bytes,
                plan.oob_bytes,
            )?;
            file.sync_all()
                .map_err(|error| RawImageError::io(raw.path(), error))?;
            bytes
        };
        fs::rename(raw.path(), request.output)
            .map_err(|error| RawImageError::io(request.output, error))?;
        raw.keep();
        bytes
    } else {
        fs::rename(packed.path(), request.output)
            .map_err(|error| RawImageError::io(request.output, error))?;
        packed.keep();
        plan.device_size
    };

    Ok(RawImageReport {
        media: plan.media,
        platform: plan.platform,
        product: plan.product,
        version: plan.version,
        board_config: plan.board_config.display().to_string(),
        flash_bytes: plan.device_size,
        output_bytes,
        page_size: (plan.media == FlashMedia::Nand).then_some(plan.page_bytes),
        oob_size: (plan.media == FlashMedia::Nand).then_some(plan.oob_bytes),
        page_table_entries: assembly.page_table_entries,
        components: assembly.components,
        skipped: plan.skipped,
        warnings: plan.warnings,
    })
}

// ---------------------------------------------------------------------------
// Board configuration (`image_cfg.json`)
// ---------------------------------------------------------------------------

/// One ordered JSON value. `serde_json::Value` sorts object keys (the
/// `preserve_order` feature is off), but the SDK packer assigns partition
/// offsets in document order, so this module keeps objects as ordered pairs.
#[derive(Clone, Debug)]
enum CfgValue {
    Null,
    #[allow(dead_code)]
    Bool(bool),
    Number(Number),
    String(String),
    Array(Vec<CfgValue>),
    Object(Vec<(String, CfgValue)>),
}

impl<'de> Deserialize<'de> for CfgValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(CfgVisitor)
    }
}

struct CfgVisitor;

impl<'de> Visitor<'de> for CfgVisitor {
    type Value = CfgValue;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON value")
    }

    fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E> {
        Ok(CfgValue::Bool(value))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
        Ok(CfgValue::Number(value.into()))
    }

    fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
        Ok(CfgValue::Number(value.into()))
    }

    fn visit_f64<E: serde::de::Error>(self, value: f64) -> Result<Self::Value, E> {
        Number::from_f64(value)
            .map(CfgValue::Number)
            .ok_or_else(|| E::custom("non-finite number"))
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
        Ok(CfgValue::String(value.to_string()))
    }

    fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
        Ok(CfgValue::String(value))
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(CfgValue::Null)
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(CfgValue::Null)
    }

    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        CfgValue::deserialize(deserializer)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut sequence: A) -> Result<Self::Value, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = sequence.next_element()? {
            items.push(item);
        }
        Ok(CfgValue::Array(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut entries = Vec::new();
        while let Some((key, value)) = map.next_entry::<String, CfgValue>()? {
            entries.push((key, value));
        }
        Ok(CfgValue::Object(entries))
    }
}

impl CfgValue {
    fn get(&self, key: &str) -> Option<&CfgValue> {
        match self {
            Self::Object(entries) => entries
                .iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value),
            _ => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(value) => Some(value),
            _ => None,
        }
    }

    fn as_u64(&self) -> Option<u64> {
        match self {
            Self::Number(number) => number.as_u64(),
            _ => None,
        }
    }

    fn as_array(&self) -> Option<&[CfgValue]> {
        match self {
            Self::Array(items) => Some(items),
            _ => None,
        }
    }

    fn as_object(&self) -> Option<&[(String, CfgValue)]> {
        match self {
            Self::Object(entries) => Some(entries),
            _ => None,
        }
    }
}

/// Mirror `mk_image.parse_image_cfg`: drop `//` comments, then tolerate
/// trailing commas before `}`/`]`.
fn config_text(text: &str) -> String {
    let mut json = String::new();
    for line in text.lines() {
        let stripped = line.trim();
        if stripped.starts_with("//") {
            continue;
        }
        match stripped.find("//") {
            Some(index) if index > 0 => json.push_str(stripped[..index].trim()),
            _ => json.push_str(stripped),
        }
    }
    json.replace(",}", "}").replace(",]", "]")
}

/// Mirror `mk_image.size_str_to_int`: `k`/`m`/`g` anywhere select a binary
/// multiplier over the digits, `0x` is hex, anything else is 0.
fn size_str_to_int(text: &str) -> u64 {
    let digits = || -> u64 {
        text.chars()
            .filter(char::is_ascii_digit)
            .collect::<String>()
            .parse()
            .unwrap_or(0)
    };
    let lower = text.to_ascii_lowercase();
    if lower.contains('k') {
        digits() * 1024
    } else if lower.contains('m') {
        digits() * 1024 * 1024
    } else if lower.contains('g') {
        digits() * 1024 * 1024 * 1024
    } else if let Some(hex) = lower.strip_prefix("0x") {
        u64::from_str_radix(hex, 16).unwrap_or(0)
    } else {
        0
    }
}

/// Parse `"2k"`/`"128k"` style geometry values into KiB.
fn digits_text(text: &str) -> Option<u32> {
    text.chars()
        .filter(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .ok()
}

/// Accept both the old (`type`/`device_id`) and new (`name`/`controller`)
/// media description used by Luban-Lite configs.
fn media_entries(root: &CfgValue, media: &CfgValue) -> Vec<(String, String, u32)> {
    let scalar_u32 = |value: &CfgValue| -> u32 {
        value
            .as_u64()
            .map(|id| id.min(u32::MAX as u64) as u32)
            .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
            .unwrap_or(0)
    };
    let mut entries = Vec::new();
    if let Some(kind) = media.get("type") {
        let types: Vec<&str> = match kind {
            CfgValue::String(value) => vec![value.as_str()],
            CfgValue::Array(items) => items.iter().filter_map(CfgValue::as_str).collect(),
            _ => Vec::new(),
        };
        let ids: Vec<&CfgValue> = match media.get("device_id") {
            Some(CfgValue::Array(items)) => items.iter().collect(),
            Some(value) => vec![value],
            None => Vec::new(),
        };
        for (index, media_type) in types.into_iter().enumerate() {
            let controller = ids.get(index).map_or(0, |value| scalar_u32(value));
            entries.push((media_type.to_string(), media_type.to_string(), controller));
        }
    } else if let Some(names) = media.get("name").and_then(CfgValue::as_array) {
        for item in names {
            let Some(name) = item.as_str() else { continue };
            let media_type = root
                .get(name)
                .and_then(|device| device.get("type"))
                .and_then(CfgValue::as_str)
                .unwrap_or(name)
                .to_string();
            entries.push((name.to_string(), media_type, 0));
        }
        if let Some(controllers) = media.get("controller").and_then(CfgValue::as_array) {
            for (index, controller) in controllers.iter().enumerate() {
                if let Some(entry) = entries.get_mut(index) {
                    entry.2 = scalar_u32(controller);
                }
            }
        }
    }
    entries
}

struct Partition {
    name: String,
    offset: u64,
    size: u64,
}

/// One NAND geometry declared by `image.info.media.array_organization`.
#[derive(Clone, Debug)]
struct Organization {
    page_kib: u32,
    block_kib: u32,
    /// Page size exactly as written in the config, e.g. `2k`.
    page: String,
    /// Block size exactly as written in the config, e.g. `128k`.
    block: String,
    /// Erased spare bytes per page from the config, when declared.
    oob: Option<u64>,
}

impl Organization {
    /// `nand_array_org` string the SDK packer writes, e.g. `P=2K,B=128K`.
    fn geometry(&self) -> String {
        format!(
            "P={},B={}",
            self.page.to_uppercase(),
            self.block.to_uppercase()
        )
    }

    /// Product suffix the SDK packer appends for SPI NAND, e.g.
    /// `_page_2k_block_128k`.
    fn product_suffix(&self) -> String {
        format!("_page_{}_block_{}", self.page, self.block).to_lowercase()
    }

    fn page_bytes(&self) -> u64 {
        u64::from(self.page_kib) * 1024
    }

    /// Spare bytes after every page. The config declares them for most boards;
    /// otherwise use the usual ONFI layout of one spare byte per 32 data bytes
    /// (64 for 2 KiB pages, 128 for 4 KiB pages).
    fn oob_bytes(&self) -> u64 {
        self.oob.unwrap_or_else(|| self.page_bytes() / 32)
    }
}

#[derive(Debug)]
struct Target {
    key: String,
    /// File name as written in the config; may contain the SDK's `*` wildcard.
    file: String,
    required: bool,
    part: Vec<String>,
    part_offset: u64,
    part_size: u64,
}

impl Target {
    /// Resolve the SDK's `*` wildcard to the NAND geometry suffix.
    fn resolved_file(&self, suffix: &str) -> String {
        self.file.replace('*', suffix)
    }

    /// Partition field of the META record (multiple partitions joined by `;`).
    fn partition_field(&self) -> String {
        self.part.join(";")
    }
}

#[derive(Debug)]
struct BoardConfig {
    platform: String,
    product: String,
    media_type: String,
    media: FlashMedia,
    controller: u32,
    device_size: u64,
    organizations: Vec<Organization>,
    planes: u8,
    targets: Vec<Target>,
}

/// The geometry a container selects from a [`BoardConfig`].
struct Selection<'a> {
    organization: Option<&'a Organization>,
    /// Wildcard substitution for SPI NAND target file names.
    suffix: String,
}

impl BoardConfig {
    fn load(path: &Path) -> Result<Self, RawImageError> {
        let text = fs::read_to_string(path).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                // A wrong --sdk/--config is an argument problem, not I/O.
                RawImageError::invalid(format!("board config not found: {}", path.display()))
            } else {
                RawImageError::io(path, error)
            }
        })?;
        let root: CfgValue = serde_json::from_str(&config_text(&text))
            .map_err(|error| RawImageError::invalid(format!("'{}': {error}", path.display())))?;
        let fail =
            |message: String| RawImageError::invalid(format!("'{}': {message}", path.display()));

        let info = root
            .get("image")
            .and_then(|image| image.get("info"))
            .ok_or_else(|| fail("missing image.info".into()))?;
        let platform = info
            .get("platform")
            .and_then(CfgValue::as_str)
            .ok_or_else(|| fail("missing image.info.platform".into()))?
            .to_string();
        let product = info
            .get("product")
            .and_then(CfgValue::as_str)
            .ok_or_else(|| fail("missing image.info.product".into()))?
            .to_string();
        let media_cfg = info
            .get("media")
            .ok_or_else(|| fail("missing image.info.media".into()))?;
        let mut devices = media_entries(&root, media_cfg);
        if devices.len() != 1 {
            return Err(fail(format!(
                "expected one storage device in image.info.media, found {}",
                devices.len()
            )));
        }
        let (device_name, media_type, controller) = devices.remove(0);
        let media = FlashMedia::from_media_type(&media_type).ok_or_else(|| {
            fail(format!(
                "unsupported storage medium '{media_type}' (raw images are for spi-nand and spi-nor)"
            ))
        })?;
        if controller > u32::from(u8::MAX) {
            return Err(fail(format!("invalid controller id {controller}")));
        }

        let device = root
            .get(&device_name)
            .ok_or_else(|| fail(format!("device '{device_name}' is not defined")))?;
        let device_size = device
            .get("size")
            .and_then(CfgValue::as_str)
            .map(size_str_to_int)
            .unwrap_or(0);
        if device_size == 0 {
            return Err(fail(format!(
                "missing or invalid size for device '{device_name}'"
            )));
        }
        let partitions = build_partitions(device, device_size).map_err(&fail)?;

        let mut organizations = Vec::new();
        if media == FlashMedia::Nand {
            let organization = media_cfg
                .get("array_organization")
                .and_then(CfgValue::as_array)
                .ok_or_else(|| fail("missing image.info.media.array_organization".into()))?;
            for item in organization {
                let page = item
                    .get("page")
                    .and_then(CfgValue::as_str)
                    .ok_or_else(|| fail("invalid array_organization page".into()))?;
                let block = item
                    .get("block")
                    .and_then(CfgValue::as_str)
                    .ok_or_else(|| fail("invalid array_organization block".into()))?;
                let page_kib = digits_text(page)
                    .ok_or_else(|| fail(format!("invalid array_organization page '{page}'")))?;
                let block_kib = digits_text(block)
                    .ok_or_else(|| fail(format!("invalid array_organization block '{block}'")))?;
                if page_kib == 0 || block_kib < page_kib {
                    return Err(fail(format!(
                        "invalid array_organization geometry page '{page}' block '{block}'"
                    )));
                }
                let oob = item.get("oob").and_then(scalar_digits);
                organizations.push(Organization {
                    page_kib,
                    block_kib,
                    page: page.to_string(),
                    block: block.to_string(),
                    oob,
                });
            }
            if organizations.is_empty() {
                return Err(fail("empty image.info.media.array_organization".into()));
            }
        }
        let planes = match media_cfg.get("planes") {
            Some(value) => value
                .as_u64()
                .map(|planes| planes as u8)
                .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
                .unwrap_or(1),
            None => 1,
        };
        if planes > 2 {
            return Err(fail("planes should not be greater than 2".into()));
        }

        let target_cfg = root
            .get("image")
            .and_then(|image| image.get("target"))
            .ok_or_else(|| fail("missing image.target".into()))?;
        let mut targets = Vec::new();
        for (key, value) in target_cfg.as_object().unwrap_or(&[]) {
            let device_name_attr = value.get("device_name").and_then(CfgValue::as_str);
            if device_name_attr.is_some_and(|name| name != device_name) {
                continue;
            }
            let media_type_attr = value.get("media_type").and_then(CfgValue::as_str);
            if media_type_attr.is_some_and(|kind| kind != media_type) {
                continue;
            }
            let file = value
                .get("file")
                .and_then(CfgValue::as_str)
                .ok_or_else(|| fail(format!("image.target.{key} has no file")))?;
            let attrs: Vec<&str> = match value.get("attr") {
                Some(CfgValue::Array(items)) => items.iter().filter_map(CfgValue::as_str).collect(),
                Some(CfgValue::String(text)) => text.split(';').collect(),
                _ => Vec::new(),
            };
            let part: Vec<String> = value
                .get("part")
                .and_then(CfgValue::as_array)
                .ok_or_else(|| fail(format!("image.target.{key} has no part list")))?
                .iter()
                .filter_map(CfgValue::as_str)
                .map(str::to_string)
                .collect();
            let Some(first) = part.first() else {
                return Err(fail(format!("image.target.{key} has an empty part list")));
            };
            let partition = partitions
                .iter()
                .find(|partition| &partition.name == first)
                .ok_or_else(|| fail(format!("Partition {first} not found in any device")))?;
            targets.push(Target {
                key: key.clone(),
                file: file.to_string(),
                required: attrs.contains(&"required"),
                part,
                part_offset: partition.offset,
                part_size: partition.size,
            });
        }

        Ok(Self {
            platform,
            product,
            media_type,
            media,
            controller,
            device_size,
            organizations,
            planes,
            targets,
        })
    }

    /// Match a container header against this config.
    ///
    /// SPI NAND containers carry the product with a geometry suffix
    /// (`<product>_page_2k_block_128k`) and the selected geometry in
    /// `nand_array_org`; SPI NOR containers carry the bare product.
    fn select(&self, header: &ContainerHeader, media: FlashMedia) -> Result<Selection<'_>, String> {
        if self.platform != header.platform {
            return Err(format!(
                "platform '{}' does not match board config platform '{}'",
                header.platform, self.platform
            ));
        }
        if self.media != media || self.media_type != header.media_type {
            return Err(format!(
                "medium '{}' does not match board config medium '{}'",
                header.media_type, self.media_type
            ));
        }
        let selection = if media == FlashMedia::Nand {
            let (page_kib, block_kib) = parse_geometry(&header.geometry)?;
            let organization = self
                .organizations
                .iter()
                .find(|org| org.page_kib == page_kib && org.block_kib == block_kib)
                .ok_or_else(|| {
                    let declared = self
                        .organizations
                        .iter()
                        .map(Organization::geometry)
                        .collect::<Vec<_>>()
                        .join("; ");
                    format!(
                        "NAND geometry '{}' is not declared by the board config (declared: {declared})",
                        header.geometry
                    )
                })?;
            let suffix = organization.product_suffix();
            let suffixed_product = format!("{}{}", self.product, suffix);
            if header.product != self.product && header.product != suffixed_product {
                return Err(format!(
                    "product '{}' does not match board config product '{}'",
                    header.product, self.product
                ));
            }
            Selection {
                organization: Some(organization),
                suffix,
            }
        } else {
            if !header.geometry.is_empty() {
                return Err(format!(
                    "NAND geometry '{}' is not valid for a NOR board config",
                    header.geometry
                ));
            }
            if header.product != self.product {
                return Err(format!(
                    "product '{}' does not match board config product '{}'",
                    header.product, self.product
                ));
            }
            Selection {
                organization: None,
                suffix: String::new(),
            }
        };

        let controller = u8::try_from(self.controller).unwrap_or(0);
        if header.device_id.to_le_bytes() != [controller, 0, 0, 0] {
            return Err(format!(
                "media device id {} does not match board config controller {}",
                header.device_id, self.controller
            ));
        }
        Ok(selection)
    }
}

/// Parse the `nand_array_org` header field (`P=2K,B=128K`) into KiB.
fn parse_geometry(text: &str) -> Result<(u32, u32), String> {
    if text.is_empty() {
        return Err("the container does not declare NAND geometry".into());
    }
    if text.contains(';') {
        return Err(format!(
            "multi-geometry container '{text}' is not supported"
        ));
    }
    let mut page = None;
    let mut block = None;
    for field in text.split(',') {
        let Some((key, value)) = field.split_once('=') else {
            return Err(format!("malformed NAND geometry '{text}'"));
        };
        let value =
            digits_text(value).ok_or_else(|| format!("malformed NAND geometry '{text}'"))?;
        match key.trim().to_uppercase().as_str() {
            "P" => page = Some(value),
            "B" => block = Some(value),
            _ => {}
        }
    }
    match (page, block) {
        (Some(page), Some(block)) if page > 0 && block >= page => Ok((page, block)),
        _ => Err(format!("malformed NAND geometry '{text}'")),
    }
}

/// Digits of a scalar config value (string or number) as a number.
fn scalar_digits(value: &CfgValue) -> Option<u64> {
    match value {
        CfgValue::String(text) => text
            .chars()
            .filter(char::is_ascii_digit)
            .collect::<String>()
            .parse()
            .ok(),
        CfgValue::Number(number) => number.as_u64(),
        _ => None,
    }
}

/// Mirror `mk_image.img_get_part_size`: partitions accumulate in document
/// order, `-` takes the rest of the medium, and UBI volumes become
/// `part:volume` entries.
fn build_partitions(device: &CfgValue, total: u64) -> Result<Vec<Partition>, String> {
    let mut partitions = Vec::new();
    let Some(entries) = device.get("partitions").and_then(CfgValue::as_object) else {
        return Err("missing partitions object".into());
    };
    let mut offset = 0u64;
    for (name, config) in entries {
        let Some(size_str) = config.get("size").and_then(CfgValue::as_str) else {
            return Err(format!("No size value for partition: {name}"));
        };
        let mut size = size_str_to_int(size_str);
        if size_str == "-" {
            size = total.saturating_sub(offset);
        }
        if let Some(value) = config.get("offset").and_then(CfgValue::as_str) {
            offset = size_str_to_int(value);
        }
        if let Some(volumes) = config.get("ubi").and_then(CfgValue::as_object) {
            if volumes.is_empty() {
                return Err(format!("Volume of {name} is empty"));
            }
            let mut volume_offset = offset;
            for (volume, volume_config) in volumes {
                let Some(volume_size_str) = volume_config.get("size").and_then(CfgValue::as_str)
                else {
                    return Err(format!("No size value for ubi volume: {volume}"));
                };
                let volume_size = if volume_size_str == "-" {
                    size
                } else {
                    size_str_to_int(volume_size_str)
                };
                if let Some(value) = volume_config.get("offset").and_then(CfgValue::as_str) {
                    volume_offset = size_str_to_int(value);
                }
                partitions.push(Partition {
                    name: format!("{name}:{volume}"),
                    offset: volume_offset,
                    size: volume_size,
                });
                volume_offset = volume_offset.saturating_add(volume_size);
            }
            offset = volume_offset;
        } else {
            partitions.push(Partition {
                name: name.clone(),
                offset,
                size,
            });
            offset = offset.saturating_add(size);
        }
    }
    Ok(partitions)
}

// ---------------------------------------------------------------------------
// Production container validation
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct StagedFile {
    offset: u64,
    size: u64,
    crc: u32,
}

/// Identity and layout of the production container header.
struct ContainerHeader {
    platform: String,
    product: String,
    version: String,
    media_type: String,
    /// Packed controller ids (`media_dev_id`).
    device_id: u32,
    /// `nand_array_org`, e.g. `P=2K,B=128K`; empty for NOR.
    geometry: String,
    meta_start: u64,
    meta_size: u64,
    data_start: u64,
    data_size: u64,
}

fn trim_zeros(bytes: &[u8]) -> &[u8] {
    let end = bytes
        .iter()
        .rposition(|byte| *byte != 0)
        .map_or(0, |index| index + 1);
    &bytes[..end]
}

fn le_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

/// Read and sanity-check the fixed part of the AIC.FW header.
fn read_container_header(
    image: &Path,
    source: &mut File,
    length: u64,
) -> Result<ContainerHeader, RawImageError> {
    if !(HEADER_RECORD_SIZE as u64..=MAX_CONTAINER_SIZE).contains(&length) {
        return Err(RawImageError::invalid("unexpected container size"));
    }
    let mut raw = [0u8; HEADER_RECORD_SIZE];
    source
        .seek(SeekFrom::Start(0))
        .and_then(|_| source.read_exact(&mut raw))
        .map_err(|error| RawImageError::io(image, error))?;
    if trim_zeros(&raw[0..8]) != b"AIC.FW" {
        return Err(RawImageError::invalid("not an AIC.FW production image"));
    }
    let text = |start: usize, end: usize| {
        String::from_utf8_lossy(trim_zeros(&raw[start..end])).into_owned()
    };
    let header = ContainerHeader {
        platform: text(8, 72),
        product: text(72, 136),
        version: text(136, 200),
        media_type: text(200, 264),
        device_id: le_u32(&raw, 264),
        geometry: text(268, 332),
        meta_start: le_u32(&raw, 332) as u64,
        meta_size: le_u32(&raw, 336) as u64,
        data_start: le_u32(&raw, 340) as u64,
        data_size: le_u32(&raw, 344) as u64,
    };
    if header.meta_start != DATA_ALIGNED_SIZE
        || !header.meta_size.is_multiple_of(META_SIZE)
        || header.meta_start + header.meta_size != header.data_start
        || header.data_start + header.data_size != length
    {
        return Err(RawImageError::invalid("invalid container layout"));
    }
    if header.media_type.contains(';') {
        return Err(RawImageError::invalid(
            "multi-device containers are not supported",
        ));
    }
    Ok(header)
}

/// Validate component META records and CRCs against the board config.
fn validate_container(
    image: &Path,
    source: &mut File,
    header: &ContainerHeader,
    config: &BoardConfig,
    suffix: &str,
) -> Result<HashMap<String, StagedFile>, RawImageError> {
    let by_key: HashMap<&str, &Target> = config
        .targets
        .iter()
        .map(|target| (target.key.as_str(), target))
        .collect();
    let mut seen = HashSet::new();
    let mut staged: HashMap<String, StagedFile> = HashMap::new();
    let mut record = [0u8; META_RECORD_SIZE];
    let mut meta_offset = header.meta_start;
    while meta_offset < header.data_start {
        source
            .seek(SeekFrom::Start(meta_offset))
            .and_then(|_| source.read_exact(&mut record))
            .map_err(|error| RawImageError::io(image, error))?;
        if trim_zeros(&record[0..8]) != b"META" {
            return Err(RawImageError::invalid("invalid component magic"));
        }
        let Some(name) = std::str::from_utf8(trim_zeros(&record[8..72])).ok() else {
            return Err(RawImageError::invalid("component name is not ASCII"));
        };
        if !name.starts_with("image.target.") {
            meta_offset += META_SIZE;
            continue;
        }
        let key = &name["image.target.".len()..];
        let Some(target) = by_key.get(key) else {
            return Err(RawImageError::invalid(format!(
                "unexpected or duplicate component {name}"
            )));
        };
        if !seen.insert(key.to_string()) {
            return Err(RawImageError::invalid(format!(
                "unexpected or duplicate component {name}"
            )));
        }
        let partition = trim_zeros(&record[72..104]);
        let part_offset = le_u32(&record, 104) as u64;
        let part_size = le_u32(&record, 108) as u64;
        let device = trim_zeros(&record[112..132]);
        let device_id = le_u32(&record, 132);
        let offset = le_u32(&record, 136) as u64;
        let size = le_u32(&record, 140) as u64;
        let crc = le_u32(&record, 144);
        let filename = trim_zeros(&record[216..280]);
        let file = target.resolved_file(suffix);
        if device != config.media_type.as_bytes()
            || device_id != config.controller
            || partition != target.partition_field().as_bytes()
            || part_offset != target.part_offset
            || part_size != target.part_size
            || offset < header.data_start
            || !(offset - header.data_start).is_multiple_of(DATA_ALIGNED_SIZE)
            || size == 0
            || size > part_size
            || offset + size > header.data_size + header.data_start
        {
            return Err(RawImageError::invalid(format!("invalid layout for {name}")));
        }
        let base_name = Path::new(&file).file_name().and_then(|file| file.to_str());
        if base_name != Some(file.as_str()) || filename != file.as_bytes() {
            return Err(RawImageError::invalid(format!(
                "unexpected filename for {name}"
            )));
        }
        let actual =
            crc32_range(source, offset, size).map_err(|error| RawImageError::io(image, error))?;
        if actual != crc {
            return Err(RawImageError::invalid(format!("CRC mismatch for {name}")));
        }
        if let Some(existing) = staged.get(&file) {
            if existing.size != size
                || !ranges_equal(source, existing.offset, offset, size)
                    .map_err(|error| RawImageError::io(image, error))?
            {
                return Err(RawImageError::invalid(format!(
                    "different payloads for {file}"
                )));
            }
        } else {
            staged.insert(file, StagedFile { offset, size, crc });
        }
        meta_offset += META_SIZE;
    }

    for target in &config.targets {
        if target.required && !seen.contains(&target.key) {
            return Err(RawImageError::invalid(format!(
                "missing required component {}",
                target.key
            )));
        }
    }

    Ok(staged)
}

fn crc32_range(source: &mut File, offset: u64, size: u64) -> io::Result<u32> {
    source.seek(SeekFrom::Start(offset))?;
    let mut hasher = crc32fast::Hasher::new();
    let mut buffer = vec![0u8; 64 * 1024];
    let mut remaining = size;
    while remaining > 0 {
        let want = remaining.min(buffer.len() as u64) as usize;
        source.read_exact(&mut buffer[..want])?;
        hasher.update(&buffer[..want]);
        remaining -= want as u64;
    }
    Ok(hasher.finalize())
}

fn ranges_equal(source: &mut File, first: u64, second: u64, size: u64) -> io::Result<bool> {
    let mut left = vec![0u8; 64 * 1024];
    let mut right = vec![0u8; 64 * 1024];
    let mut done = 0u64;
    while done < size {
        let want = (size - done).min(left.len() as u64) as usize;
        source.seek(SeekFrom::Start(first + done))?;
        source.read_exact(&mut left[..want])?;
        source.seek(SeekFrom::Start(second + done))?;
        source.read_exact(&mut right[..want])?;
        if left[..want] != right[..want] {
            return Ok(false);
        }
        done += want as u64;
    }
    Ok(true)
}

// ---------------------------------------------------------------------------
// Plan
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct BlockInfo {
    start: u32,
    /// Last reserved block. Negative when a NAND partition is smaller than one
    /// erase block (the SDK then rejects the component).
    last: i64,
    used: u32,
}

/// Reserve the same blocks `mk_image._calc_block_info` reserves.
fn block_info(
    media: FlashMedia,
    part_offset: u64,
    part_size: u64,
    filesize: u64,
    block_kib: u32,
) -> BlockInfo {
    let (units, total) = match media {
        FlashMedia::Nand => {
            let block_bytes = u64::from(block_kib.max(1)) * 1024;
            (block_bytes, part_size / block_bytes)
        }
        FlashMedia::Nor => (64 * 1024, 0),
    };
    let start = part_offset / units;
    let used = filesize.div_ceil(units);
    let last = match media {
        FlashMedia::Nand => start as i64 + total as i64 - 1,
        FlashMedia::Nor => (start + used) as i64 - 1,
    };
    BlockInfo {
        start: clamp_u32(start),
        last,
        used: clamp_u32(used),
    }
}

fn clamp_u32(value: u64) -> u32 {
    value.min(u32::MAX as u64) as u32
}

#[derive(Debug)]
struct PlannedWrite {
    name: String,
    file: String,
    partition: String,
    source_offset: u64,
    size: u64,
    crc: u32,
    flash_offset: u64,
    part_offset: u64,
    part_size: u64,
    blocks: BlockInfo,
}

#[derive(Debug)]
struct Plan {
    media: FlashMedia,
    board_config: PathBuf,
    platform: String,
    product: String,
    version: String,
    device_size: u64,
    page_kib: u32,
    block_kib: u32,
    page_bytes: u64,
    oob_bytes: u64,
    planes: u8,
    writes: Vec<PlannedWrite>,
    spl: Option<StagedFile>,
    skipped: Vec<String>,
    warnings: Vec<String>,
}

impl Plan {
    fn build(
        request: &RawImageRequest<'_>,
        length: u64,
        source: &mut File,
    ) -> Result<Self, RawImageError> {
        let header = read_container_header(request.image, source, length)?;
        let media = FlashMedia::from_media_type(&header.media_type).ok_or_else(|| {
            RawImageError::invalid(format!(
                "unsupported storage medium '{}' (raw images are for spi-nand and spi-nor)",
                header.media_type
            ))
        })?;
        if let Some(expected) = request.media {
            if expected != media {
                return Err(RawImageError::invalid(format!(
                    "the production image is a {} image, not {}",
                    media.upper(),
                    expected.upper()
                )));
            }
        }
        let board_path = request.config;
        let config = BoardConfig::load(board_path)?;
        let selection = config.select(&header, media).map_err(|message| {
            RawImageError::invalid(format!("'{}': {message}", board_path.display()))
        })?;
        let staged =
            validate_container(request.image, source, &header, &config, &selection.suffix)?;
        let (page_kib, block_kib, page_bytes, oob_bytes) = match selection.organization {
            Some(organization) => (
                organization.page_kib,
                organization.block_kib,
                organization.page_bytes(),
                organization.oob_bytes(),
            ),
            None => (0, 0, 0, 0),
        };

        let mut writes = Vec::new();
        let mut skipped = Vec::new();
        let mut warnings = Vec::new();
        for target in &config.targets {
            let file = target.resolved_file(&selection.suffix);
            let Some(staged_file) = staged.get(&file) else {
                skipped.push(target.key.clone());
                continue;
            };
            let mut filesize = staged_file.size.div_ceil(DATA_ALIGNED_SIZE) * DATA_ALIGNED_SIZE;
            let page_table = if target.key == "spl" && media == FlashMedia::Nand {
                filesize += page_bytes;
                page_bytes
            } else {
                0
            };
            let blocks = block_info(
                media,
                target.part_offset,
                target.part_size,
                filesize,
                block_kib,
            );
            if media == FlashMedia::Nand {
                let total = target.part_size / (u64::from(block_kib.max(1)) * 1024);
                if total - u64::from(blocks.used) <= total / 50 {
                    warnings.push(format!(
                        "Part {} reserved blocks are less than 2%, bad blocks may cause burning failures",
                        target.part[0]
                    ));
                }
                if blocks.last < i64::from(blocks.start) + i64::from(blocks.used) - 1 {
                    return Err(RawImageError::invalid(format!(
                        "File {} exceeds the part {} size",
                        file, target.part[0]
                    )));
                }
            }
            if filesize > target.part_size {
                return Err(RawImageError::invalid(format!(
                    "file {} size({}) exceeds {} partition size({})",
                    file, filesize, target.part[0], target.part_size
                )));
            }
            if target.part_offset + target.part_size > config.device_size {
                return Err(RawImageError::invalid(format!(
                    "unexpected {} image size: partition {} ends at {} bytes, but the board config declares {} bytes of flash",
                    media.upper(),
                    target.part[0],
                    target.part_offset + target.part_size,
                    config.device_size
                )));
            }
            let source_offset = staged_file.offset;
            let size = staged_file.size;
            let crc = staged_file.crc;
            writes.push(PlannedWrite {
                name: target.key.clone(),
                file,
                partition: target.part[0].clone(),
                source_offset,
                size,
                crc,
                flash_offset: target.part_offset + page_table,
                part_offset: target.part_offset,
                part_size: target.part_size,
                blocks,
            });
        }
        let spl = config
            .targets
            .iter()
            .find(|target| target.key == "spl")
            .map(|target| target.resolved_file(&selection.suffix))
            .and_then(|file| staged.get(&file).cloned());
        if media == FlashMedia::Nand && spl.is_none() {
            return Err(RawImageError::invalid(
                "the NAND image needs an image.target.spl component for the page table",
            ));
        }
        Ok(Self {
            media,
            board_config: board_path.to_path_buf(),
            platform: header.platform,
            product: header.product,
            version: header.version,
            device_size: config.device_size,
            page_kib,
            block_kib,
            page_bytes,
            oob_bytes,
            planes: config.planes,
            writes,
            spl,
            skipped,
            warnings,
        })
    }
}

// ---------------------------------------------------------------------------
// Burner assembly
// ---------------------------------------------------------------------------

struct Assembly {
    components: Vec<RawImageComponent>,
    page_table_entries: Option<u32>,
}

fn assemble(plan: &Plan, out: &mut File, source: &mut File) -> Result<Assembly, RawImageError> {
    let flash_size = plan.device_size;
    out.seek(SeekFrom::Start(0))
        .and_then(|_| out.set_len(0))
        .map_err(|error| RawImageError::io("<output>", error))?;
    let fill = vec![0xFFu8; 1024 * 1024];
    let mut remaining = flash_size;
    while remaining > 0 {
        let want = remaining.min(fill.len() as u64) as usize;
        out.write_all(&fill[..want])
            .map_err(|error| RawImageError::io("<output>", error))?;
        remaining -= want as u64;
    }

    let mut page_table_entries = None;
    if plan.media == FlashMedia::Nand {
        let spl = plan.spl.clone().ok_or_else(|| {
            RawImageError::invalid("the NAND image needs an image.target.spl component")
        })?;
        let mut data = vec![0u8; spl.size as usize];
        source
            .seek(SeekFrom::Start(spl.offset))
            .and_then(|_| source.read_exact(&mut data))
            .map_err(|error| RawImageError::io("<image>", error))?;
        let table = page_table(&data, plan.page_kib, plan.block_kib, plan.planes)?;
        page_table_entries = Some(le_u32(&table, 4));
        out.seek(SeekFrom::Start(0))
            .and_then(|_| out.write_all(&table))
            .map_err(|error| RawImageError::io("<output>", error))?;
    }

    let mut components = Vec::with_capacity(plan.writes.len());
    for write in &plan.writes {
        copy_range(
            source,
            write.source_offset,
            write.size,
            out,
            write.flash_offset,
        )
        .map_err(|error| RawImageError::io("<output>", error))?;
        components.push(RawImageComponent {
            name: write.name.clone(),
            file: write.file.clone(),
            partition: write.partition.clone(),
            flash_offset: write.flash_offset,
            size: write.size,
            crc: write.crc,
            part_offset: write.part_offset,
            part_size: write.part_size,
            start_block: write.blocks.start,
            last_block: write.blocks.last.max(0) as u32,
            used_blocks: write.blocks.used,
        });
    }
    out.flush()
        .map_err(|error| RawImageError::io("<output>", error))?;
    Ok(Assembly {
        components,
        page_table_entries,
    })
}

fn copy_range(
    source: &mut File,
    source_offset: u64,
    size: u64,
    out: &mut File,
    out_offset: u64,
) -> io::Result<()> {
    source.seek(SeekFrom::Start(source_offset))?;
    out.seek(SeekFrom::Start(out_offset))?;
    let mut buffer = vec![0u8; 1024 * 1024];
    let mut remaining = size;
    while remaining > 0 {
        let want = remaining.min(buffer.len() as u64) as usize;
        source.read_exact(&mut buffer[..want])?;
        out.write_all(&buffer[..want])?;
        remaining -= want as u64;
    }
    Ok(())
}

/// Ones-complement sum of the little-endian 32-bit words of `data`.
///
/// This is `aic_calc_checksum` in the SDK and `calc_page_checksum` in
/// `boot_res_nand.c`; a short tail group counts its low bytes only (the SDK
/// computes page checksums from short reads exactly this way).
fn page_checksum(data: &[u8]) -> u32 {
    let mut total = 0u32;
    for chunk in data.chunks(4) {
        let mut word = [0u8; 4];
        word[..chunk.len()].copy_from_slice(chunk);
        total = total.wrapping_add(u32::from_le_bytes(word));
    }
    !total
}

/// Build the `struct nand_page_table` page that precedes the SPL.
///
/// Mirrors `mk_image.img_gen_page_table`: entry 0 describes the table itself,
/// entries 1..=100 map SPL page `i-1` to flash page `i`, and pages 101.. map
/// into the second plane slot through `pageaddr2`.
fn page_table(
    spl: &[u8],
    page_kib: u32,
    block_kib: u32,
    planes: u8,
) -> Result<Vec<u8>, RawImageError> {
    if page_kib == 0 || block_kib == 0 {
        return Err(RawImageError::invalid(
            "missing NAND array_organization geometry",
        ));
    }
    let step = usize::try_from(page_kib)
        .ok()
        .and_then(|kib| kib.checked_mul(1024))
        .filter(|step| *step > 0)
        .ok_or_else(|| RawImageError::invalid("invalid NAND page size"))?;
    let pages_per_block = block_kib / page_kib;
    if !(1..=255).contains(&pages_per_block) {
        return Err(RawImageError::invalid(
            "invalid NAND pages per block in array_organization",
        ));
    }
    let aligned = (spl.len() as u64).div_ceil(DATA_ALIGNED_SIZE) * DATA_ALIGNED_SIZE;
    let page_count = aligned / step as u64;
    if page_count as usize + 1 > 2 * PAGE_TABLE_MAX_ENTRY {
        return Err(RawImageError::invalid("SPL too large, more than 400K."));
    }
    let last_page = page_count as u32 + 1;
    let page_sum = |page: u32| -> u32 {
        let offset = (page as usize - 1) * step;
        if offset >= spl.len() {
            0xFFFF_FFFF
        } else {
            page_checksum(&spl[offset..(offset + step).min(spl.len())])
        }
    };

    let mut table = Vec::with_capacity(step);
    table.extend_from_slice(b"AICP");
    table.extend_from_slice(&last_page.to_le_bytes());
    table.extend_from_slice(&(step as u16).to_le_bytes());
    table.push(pages_per_block as u8);
    table.push(0xFF);
    table.push(planes);
    table.extend_from_slice(&[0xFF; 7]);

    let mut push_entry = |index: u32, second: u32| {
        // `mk_image` uses a running `pageaddr1` variable: the emitted word is
        // masked out out beyond the SPL's last page, but the checksum below
        // still follows the raw index.
        if index < PAGE_TABLE_MAX_ENTRY as u32 && index <= last_page {
            table.extend_from_slice(&index.to_le_bytes());
        } else {
            table.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        }
        if second < 2 * PAGE_TABLE_MAX_ENTRY as u32 && second <= last_page {
            table.extend_from_slice(&second.to_le_bytes());
            table.extend_from_slice(&page_sum(second).to_le_bytes());
            table.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        } else {
            table.extend_from_slice(&[0xFF; 12]);
        }
        if index < PAGE_TABLE_MAX_ENTRY as u32 {
            let checksum = if index == 0 { 0 } else { page_sum(index) };
            table.extend_from_slice(&checksum.to_le_bytes());
        } else {
            table.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        }
    };

    push_entry(0, PAGE_TABLE_MAX_ENTRY as u32);
    for index in 1..PAGE_TABLE_MAX_ENTRY as u32 {
        push_entry(index, PAGE_TABLE_MAX_ENTRY as u32 + index);
    }
    if table.len() > step {
        return Err(RawImageError::invalid(
            "NAND page size is too small for the page table",
        ));
    }
    table.resize(step, 0xFF);
    let checksum = page_checksum(&table);
    table[36..40].copy_from_slice(&checksum.to_le_bytes());
    Ok(table)
}

/// Append erased bytes after every NAND page, using the board's geometry.
fn interleave_oob(
    packed: &Path,
    out: &mut File,
    output: &Path,
    page_bytes: u64,
    oob_bytes: u64,
) -> Result<u64, RawImageError> {
    let mut source = File::open(packed).map_err(|error| RawImageError::io(packed, error))?;
    let size = source
        .metadata()
        .map_err(|error| RawImageError::io(packed, error))?
        .len();
    if page_bytes == 0 || oob_bytes > page_bytes {
        return Err(RawImageError::invalid(
            "invalid NAND page geometry for OOB interleaving",
        ));
    }
    if !size.is_multiple_of(page_bytes) {
        return Err(RawImageError::invalid(
            "the packed NAND image is not page aligned",
        ));
    }
    let mut page = vec![0u8; usize::try_from(page_bytes).unwrap_or(0)];
    let oob = vec![0xFFu8; usize::try_from(oob_bytes).unwrap_or(0)];
    let mut remaining = size;
    while remaining > 0 {
        source
            .read_exact(&mut page)
            .and_then(|_| out.write_all(&page))
            .and_then(|_| out.write_all(&oob))
            .map_err(|error| RawImageError::io(output, error))?;
        remaining -= page_bytes;
    }
    Ok(size / page_bytes * (page_bytes + oob_bytes))
}

// ---------------------------------------------------------------------------
// Temporary files
// ---------------------------------------------------------------------------

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempFile {
    path: Option<PathBuf>,
}

impl TempFile {
    fn create(directory: &Path, prefix: &str) -> Result<Self, RawImageError> {
        for _ in 0..16 {
            let unique = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let name = format!("{prefix}{}-{unique}.tmp", std::process::id());
            let path = directory.join(name);
            match OpenOptions::new()
                .write(true)
                .read(true)
                .create_new(true)
                .open(&path)
            {
                Ok(_) => return Ok(Self { path: Some(path) }),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(RawImageError::io(directory, error)),
            }
        }
        Err(RawImageError::invalid(format!(
            "cannot create a temporary file in '{}'",
            directory.display()
        )))
    }

    fn path(&self) -> &Path {
        self.path.as_deref().expect("temporary path is present")
    }

    /// Keep the file; used after a successful rename.
    fn keep(mut self) {
        self.path.take();
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `img_gen_page_table` output for a deterministic SPL
    /// (`(i * 37 + 11) % 251`), produced by Luban-Lite's `mk_image.py` with
    /// page 2k, block 128k and one plane.
    const PAGE_TABLE_VECTORS: &str = include_str!("raw_image_testdata.txt");

    const BOARD_SMALL: &str = r#"
{
    "spi-nand": { // Device, the name matches image:info:media:type
        "size": "128m", // Size of SPI NAND
        "partitions": {
            "spl":  { "size": "1m" },
            "env":  { "size": "256k" },
            "env_r": { "size": "256k" },
            "os":   { "size": "-" },
        },
    },
    "image": {
        "info": {
            "platform": "d13x",
            "product": "demo88-nand",
            "version": "1.0.0",
            "media": {
                "type": "spi-nand",
                "device_id": 0,
                "planes": 1,
                "array_organization": [
                    { "page": "2k", "block": "128k", "oob": "64"},
                ],
            },
        },
        "target": {
            "spl":   { "file": "bootloader.aic", "attr": ["mtd", "required"], "part": ["spl"] },
            "env":   { "file": "env.bin", "attr": ["mtd", "optional"], "part": ["env"] },
            "env_r": { "file": "env.bin", "attr": ["mtd", "optional"], "part": ["env_r"] },
        },
    },
}
"#;

    const BOARD_SMALL_NOR: &str = r#"
{
    "spi-nor": {
        "size": "16m",
        "partitions": {
            "spl": { "size": "512k" },
            "env": { "size": "128k" },
            "os":  { "size": "-" },
        },
    },
    "image": {
        "info": {
            "platform": "d13x",
            "product": "demo88-nor",
            "version": "1.0.0",
            "media": { "type": "spi-nor", "device_id": 0 },
        },
        "target": {
            "spl": { "file": "bootloader.aic", "attr": ["mtd", "required"], "part": ["spl"] },
            "env": { "file": "env.bin", "attr": ["mtd", "optional"], "part": ["env"] },
        },
    },
}
"#;

    /// A 2 MiB SPI NOR board: geometry comes from the config, not a constant.
    const BOARD_G72_NOR: &str = r#"
{
    "spi-nor": {
        "size": "2m",
        "partitions": {
            "spl": { "size": "512k" },
            "env": { "size": "128k" },
            "os":  { "size": "-" },
        },
    },
    "image": {
        "info": {
            "platform": "g72x",
            "product": "demo48-nor",
            "version": "1.0.0",
            "media": { "type": "spi-nor", "device_id": 0 },
        },
        "target": {
            "spl": { "file": "bootloader.aic", "attr": ["mtd", "required"], "part": ["spl"] },
            "env": { "file": "env.bin", "attr": ["mtd", "optional"], "part": ["env"] },
        },
    },
}
"#;

    /// Two NAND geometries in one config, as the real d12p boards declare.
    const BOARD_DUAL_NAND: &str = r#"
{
    "spi-nand": {
        "size": "128m",
        "partitions": {
            "spl": { "size": "1m" },
            "env": { "size": "256k" },
            "os":  { "size": "-" },
        },
    },
    "image": {
        "info": {
            "platform": "d21x",
            "product": "demo88_nand",
            "version": "1.0.0",
            "media": {
                "type": "spi-nand",
                "device_id": 0,
                "planes": 1,
                "array_organization": [
                    { "page": "2k", "block": "128k", "oob": "64" },
                    { "page": "4k", "block": "256k" },
                ],
            },
        },
        "target": {
            "spl": { "file": "bootloader.aic", "attr": ["mtd", "required"], "part": ["spl"] },
            "env": { "file": "env.bin", "attr": ["mtd", "optional"], "part": ["env"] },
        },
    },
}
"#;

    #[test]
    fn config_parser_keeps_order_and_drops_comments() {
        let value: CfgValue = serde_json::from_str(&config_text(BOARD_SMALL)).unwrap();
        let partitions = value
            .get("spi-nand")
            .and_then(|device| device.get("partitions"))
            .and_then(CfgValue::as_object)
            .unwrap();
        let names: Vec<&str> = partitions.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["spl", "env", "env_r", "os"]);
        assert_eq!(
            value
                .get("image")
                .and_then(|image| image.get("target"))
                .and_then(CfgValue::as_object)
                .unwrap()
                .len(),
            3
        );
    }

    #[test]
    fn size_strings_match_the_sdk_rules() {
        assert_eq!(size_str_to_int("128m"), 128 * 1024 * 1024);
        assert_eq!(size_str_to_int("512k"), 512 * 1024);
        assert_eq!(size_str_to_int("2g"), 2 * 1024 * 1024 * 1024);
        assert_eq!(size_str_to_int("0x1000"), 0x1000);
        assert_eq!(size_str_to_int("4096"), 0);
        assert_eq!(size_str_to_int("-"), 0);
        assert_eq!(size_str_to_int("1.5m"), 15 * 1024 * 1024);
    }

    #[test]
    fn partition_table_accumulates_in_document_order() {
        let value: CfgValue = serde_json::from_str(&config_text(BOARD_SMALL)).unwrap();
        let device = value.get("spi-nand").unwrap();
        let total = size_str_to_int("128m");
        let partitions = build_partitions(device, total).unwrap();
        let layout: Vec<(&str, u64, u64)> = partitions
            .iter()
            .map(|partition| (partition.name.as_str(), partition.offset, partition.size))
            .collect();
        assert_eq!(
            layout,
            [
                ("spl", 0, 1 << 20),
                ("env", 1 << 20, 256 << 10),
                ("env_r", (1 << 20) + (256 << 10), 256 << 10),
                (
                    "os",
                    (1 << 20) + 2 * (256 << 10),
                    total - (1 << 20) - 2 * (256 << 10)
                ),
            ]
        );
    }

    fn reference_spl(size: usize) -> Vec<u8> {
        (0..size)
            .map(|index| ((index * 37 + 11) % 251) as u8)
            .collect()
    }

    #[test]
    fn page_table_matches_the_sdk_reference() {
        let mut lines = PAGE_TABLE_VECTORS.lines();
        for expected_len in [5000usize, 300_000] {
            let line = lines.next().expect("reference vector");
            let mut parts = line.split_whitespace();
            assert_eq!(parts.next(), Some(expected_len.to_string().as_str()));
            let hex = parts.next().expect("hex payload");
            let expected: Vec<u8> = hex
                .as_bytes()
                .chunks(2)
                .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
                .collect();
            let table = page_table(&reference_spl(expected_len), 2, 128, 1).unwrap();
            assert_eq!(table, expected, "page table for {expected_len} bytes");
        }
        assert!(lines.next().is_none());
    }

    #[test]
    fn page_table_rejects_oversized_spl() {
        let error = page_table(&vec![0u8; 500_000], 2, 128, 1).unwrap_err();
        assert!(error.to_string().contains("SPL too large"));
    }

    #[test]
    fn page_checksum_matches_the_ones_complement_sum() {
        assert_eq!(page_checksum(&[]), 0xFFFF_FFFF);
        // 512 erased words sum to 0xFFFFFE00, so the complement is 0x1FF.
        assert_eq!(page_checksum(&[0xFF; 2048]), 0x1FF);
        assert_eq!(page_checksum(&[0x01, 0x02, 0x03]), !0x0003_0201u32);
    }

    // -----------------------------------------------------------------------
    // End-to-end assembly with small synthetic inputs
    // -----------------------------------------------------------------------

    struct Layout {
        root: PathBuf,
        config: PathBuf,
        image: PathBuf,
        platform: String,
        image_product: String,
        media: FlashMedia,
        geometry: String,
        device_size: u64,
        partitions: Vec<(String, u64, u64)>,
    }

    impl Layout {
        fn new(tag: &str, config: &str) -> Self {
            Self::with_organization(tag, config, None)
        }

        /// Write a synthetic board config and container. `organization` selects
        /// the NAND `array_organization` entry the container was built for.
        fn with_organization(tag: &str, config: &str, organization: Option<usize>) -> Self {
            let root = std::env::temp_dir().join(format!(
                "aic-raw-image-{tag}-{}-{}",
                std::process::id(),
                TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&root);
            let parsed = serde_json::from_str::<CfgValue>(&config_text(config)).unwrap();
            let info = parsed
                .get("image")
                .and_then(|image| image.get("info"))
                .unwrap();
            let platform = info
                .get("platform")
                .and_then(CfgValue::as_str)
                .unwrap()
                .to_string();
            let product = info
                .get("product")
                .and_then(CfgValue::as_str)
                .unwrap()
                .to_string();
            let media_cfg = info.get("media").unwrap();
            let devices = media_entries(&parsed, media_cfg);
            let (device_name, media_type, _) = &devices[0];
            let media = FlashMedia::from_media_type(media_type).unwrap();
            let device = parsed.get(device_name).unwrap();
            let device_size = device
                .get("size")
                .and_then(CfgValue::as_str)
                .map(size_str_to_int)
                .unwrap();
            let partitions = build_partitions(device, device_size)
                .unwrap()
                .into_iter()
                .map(|partition| (partition.name, partition.offset, partition.size))
                .collect();
            let (geometry, image_product) = if media == FlashMedia::Nand {
                let organizations = media_cfg
                    .get("array_organization")
                    .and_then(CfgValue::as_array)
                    .unwrap();
                let item = &organizations[organization.unwrap_or(0)];
                let page = item.get("page").and_then(CfgValue::as_str).unwrap();
                let block = item.get("block").and_then(CfgValue::as_str).unwrap();
                let suffix = format!("_page_{page}_block_{block}").to_lowercase();
                (
                    format!("P={},B={}", page.to_uppercase(), block.to_uppercase()),
                    format!("{product}{suffix}"),
                )
            } else {
                (String::new(), product.clone())
            };
            let pack = root.join("pack");
            fs::create_dir_all(&pack).unwrap();
            fs::write(pack.join("image_cfg.json"), config).unwrap();
            fs::create_dir_all(root.join("input")).unwrap();
            Self {
                image: root.join("input").join("production.img"),
                config: pack.join("image_cfg.json"),
                root,
                platform,
                image_product,
                media,
                geometry,
                device_size,
                partitions,
            }
        }

        /// Write a production container in the SDK packer's format.
        fn write_image(&self, files: &[(&str, &str, &[u8])]) {
            let mut data = Vec::new();
            // The packer always writes `image.info` first; the converter skips
            // non-target META records.
            let mut info = [0u8; META_RECORD_SIZE];
            info[..4].copy_from_slice(b"META");
            info[8..18].copy_from_slice(b"image.info");
            info[112..115].copy_from_slice(b"ram");
            info[140..144].copy_from_slice(&(DATA_ALIGNED_SIZE as u32).to_le_bytes());
            info[216..224].copy_from_slice(b"info.bin");
            let mut metas = vec![info];
            for (key, file, payload) in files {
                let (part_offset, part_size) = self
                    .partitions
                    .iter()
                    .find(|(name, _, _)| name == key)
                    .map(|(_, offset, size)| (*offset, *size))
                    .unwrap();
                let offset = 2048 + ((files.len() + 1) * META_SIZE as usize) + data.len();
                let mut meta = [0u8; META_RECORD_SIZE];
                meta[..4].copy_from_slice(b"META");
                let name = format!("image.target.{key}");
                meta[8..8 + name.len()].copy_from_slice(name.as_bytes());
                meta[72..72 + key.len()].copy_from_slice(key.as_bytes());
                meta[104..108].copy_from_slice(&(part_offset as u32).to_le_bytes());
                meta[108..112].copy_from_slice(&(part_size as u32).to_le_bytes());
                let media_type = self.media.media_type();
                meta[112..112 + media_type.len()].copy_from_slice(media_type.as_bytes());
                meta[136..140].copy_from_slice(&(offset as u32).to_le_bytes());
                meta[140..144].copy_from_slice(&(payload.len() as u32).to_le_bytes());
                meta[144..148].copy_from_slice(&crc32fast::hash(payload).to_le_bytes());
                meta[216..216 + file.len()].copy_from_slice(file.as_bytes());
                metas.push(meta);
                data.extend_from_slice(payload);
                while data.len() % DATA_ALIGNED_SIZE as usize != 0 {
                    data.push(0);
                }
            }
            let meta_size = ((files.len() + 1) * META_SIZE as usize) as u32;
            let data_start = 2048 + meta_size;
            let mut image = vec![0u8; 2048];
            image[..6].copy_from_slice(b"AIC.FW");
            image[8..8 + self.platform.len()].copy_from_slice(self.platform.as_bytes());
            let product = self.image_product.as_bytes();
            image[72..72 + product.len()].copy_from_slice(product);
            image[136..141].copy_from_slice(b"1.0.0");
            let media_type = self.media.media_type();
            image[200..200 + media_type.len()].copy_from_slice(media_type.as_bytes());
            let geometry = self.geometry.as_bytes();
            image[268..268 + geometry.len()].copy_from_slice(geometry);
            for (position, value) in [
                (332, 2048u32),
                (336, meta_size),
                (340, data_start),
                (344, data.len() as u32),
            ] {
                image[position..position + 4].copy_from_slice(&value.to_le_bytes());
            }
            for meta in &metas {
                image.extend_from_slice(meta);
                image.resize(image.len() + (META_SIZE as usize - META_RECORD_SIZE), 0);
            }
            image.resize(data_start as usize, 0);
            image.extend_from_slice(&data);
            fs::write(&self.image, &image).unwrap();
        }
    }

    impl Drop for Layout {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn payload(seed: u8, size: usize) -> Vec<u8> {
        (0..size)
            .map(|index| (index as u8).wrapping_mul(31).wrapping_add(seed))
            .collect()
    }

    fn plan_for(layout: &Layout) -> Plan {
        let mut source = File::open(&layout.image).unwrap();
        let length = source.metadata().unwrap().len();
        let request = RawImageRequest {
            config: &layout.config,
            image: &layout.image,
            output: Path::new("unused"),
            media: None,
        };
        Plan::build(&request, length, &mut source).unwrap()
    }

    fn assembly_for(layout: &Layout) -> (Assembly, Vec<u8>) {
        let plan = plan_for(layout);
        let mut out = scratch_file();
        let mut source = File::open(&layout.image).unwrap();
        let assembled = assemble(&plan, &mut out, &mut source).unwrap();
        let mut bytes = Vec::new();
        let mut reader = out.try_clone().unwrap();
        reader.seek(SeekFrom::Start(0)).unwrap();
        reader.read_to_end(&mut bytes).unwrap();
        (assembled, bytes)
    }

    fn scratch_file() -> File {
        let path = std::env::temp_dir().join(format!(
            "aic-raw-image-out-{}-{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        let _ = fs::remove_file(&path);
        file
    }

    fn convert_request<'a>(layout: &'a Layout, output: &'a Path) -> RawImageRequest<'a> {
        RawImageRequest {
            config: &layout.config,
            image: &layout.image,
            output,
            media: None,
        }
    }

    #[test]
    fn assembles_a_nand_image_with_page_table() {
        let layout = Layout::new("nand", BOARD_SMALL);
        let spl = payload(1, 5000);
        let env = payload(2, 4096);
        layout.write_image(&[("spl", "bootloader.aic", &spl), ("env", "env.bin", &env)]);
        let (assembled, bytes) = assembly_for(&layout);
        assert_eq!(bytes.len(), layout.device_size as usize);
        assert_eq!(&bytes[..4], b"AICP");
        // The stored checksum makes the raw word sum 0xFFFFFFFF, so the
        // complement that `page_checksum` returns is zero.
        assert_eq!(page_checksum(&bytes[..2048]), 0);
        assert_eq!(le_u32(&bytes, 4), 4); // 3 SPL pages plus the table
        assert_eq!(assembled.page_table_entries, Some(4));
        let spl_component = assembled
            .components
            .iter()
            .find(|component| component.name == "spl")
            .unwrap();
        assert_eq!(spl_component.flash_offset, 2048);
        assert_eq!(spl_component.size, 5000);
        assert_eq!(&bytes[2048..2048 + spl.len()], spl.as_slice());
        assert!(bytes[2048 + spl.len()..256 * 1024]
            .iter()
            .all(|byte| *byte == 0xFF));
        let env_component = assembled
            .components
            .iter()
            .find(|component| component.name == "env")
            .unwrap();
        assert_eq!(env_component.flash_offset, 1024 * 1024);
        assert_eq!(&bytes[1024 * 1024..1024 * 1024 + env.len()], env.as_slice());
    }

    #[test]
    fn shares_a_payload_between_redundant_targets() {
        let layout = Layout::new("shared", BOARD_SMALL);
        let spl = payload(3, 3000);
        let env = payload(4, 4096);
        layout.write_image(&[
            ("spl", "bootloader.aic", &spl),
            ("env", "env.bin", &env),
            ("env_r", "env.bin", &env),
        ]);
        let (assembled, bytes) = assembly_for(&layout);
        assert_eq!(assembled.components.len(), 3);
        let first = (1 << 20) as usize;
        let second = first + 256 * 1024;
        assert_eq!(&bytes[first..first + env.len()], env.as_slice());
        assert_eq!(&bytes[second..second + env.len()], env.as_slice());
    }

    #[test]
    fn assembles_a_nor_image_without_a_page_table() {
        let layout = Layout::new("nor", BOARD_SMALL_NOR);
        let spl = payload(5, 3000);
        layout.write_image(&[("spl", "bootloader.aic", &spl)]);
        let (assembled, bytes) = assembly_for(&layout);
        assert_eq!(bytes.len(), layout.device_size as usize);
        assert_eq!(assembled.page_table_entries, None);
        assert_eq!(&bytes[..spl.len()], spl.as_slice());
        assert!(bytes[spl.len()..].iter().all(|byte| *byte == 0xFF));
        assert_eq!(assembled.components.len(), 1);
    }

    #[test]
    fn rejects_a_production_image_for_another_board() {
        let layout = Layout::new("reject", BOARD_SMALL);
        let spl = payload(6, 5000);
        layout.write_image(&[("spl", "bootloader.aic", &spl)]);
        let mut image = fs::read(&layout.image).unwrap();
        image[72..136].fill(0);
        image[72..77].copy_from_slice(b"other");
        fs::write(&layout.image, &image).unwrap();
        let mut source = File::open(&layout.image).unwrap();
        let length = source.metadata().unwrap().len();
        let request = RawImageRequest {
            config: &layout.config,
            image: &layout.image,
            output: Path::new("unused"),
            media: None,
        };
        let error = Plan::build(&request, length, &mut source).unwrap_err();
        assert!(error.is_invalid());
        assert!(error.to_string().contains("does not match board config"));
    }

    #[test]
    fn rejects_a_corrupted_payload() {
        let layout = Layout::new("crc", BOARD_SMALL);
        let spl = payload(7, 5000);
        layout.write_image(&[("spl", "bootloader.aic", &spl)]);
        let mut image = fs::read(&layout.image).unwrap();
        let header = &image[..2048];
        let data_start = le_u32(header, 340) as usize;
        image[data_start] ^= 0xFF;
        fs::write(&layout.image, &image).unwrap();
        let mut source = File::open(&layout.image).unwrap();
        let length = source.metadata().unwrap().len();
        let request = RawImageRequest {
            config: &layout.config,
            image: &layout.image,
            output: Path::new("unused"),
            media: None,
        };
        let error = Plan::build(&request, length, &mut source).unwrap_err();
        assert!(error.to_string().contains("CRC mismatch"));
    }

    #[test]
    fn rejects_a_medium_that_does_not_match_the_image() {
        let layout = Layout::new("medium", BOARD_SMALL_NOR);
        let spl = payload(8, 3000);
        layout.write_image(&[("spl", "bootloader.aic", &spl)]);
        let mut source = File::open(&layout.image).unwrap();
        let length = source.metadata().unwrap().len();
        let request = RawImageRequest {
            config: &layout.config,
            image: &layout.image,
            output: Path::new("unused"),
            media: Some(FlashMedia::Nand),
        };
        let error = Plan::build(&request, length, &mut source).unwrap_err();
        assert!(error.to_string().contains("not NAND"));
    }

    #[test]
    fn convert_writes_nor_and_refuses_to_overwrite() {
        let layout = Layout::new("convert", BOARD_SMALL_NOR);
        let spl = payload(9, 3000);
        layout.write_image(&[("spl", "bootloader.aic", &spl)]);
        let output = layout.root.join("out/nor.raw");
        fs::create_dir_all(output.parent().unwrap()).unwrap();
        let request = convert_request(&layout, &output);
        let report = convert(&request).unwrap();
        assert_eq!(report.media, FlashMedia::Nor);
        assert_eq!(report.output_bytes, layout.device_size);
        assert_eq!(report.flash_bytes, layout.device_size);
        assert_eq!(report.page_size, None);
        assert_eq!(report.board_config, layout.config.display().to_string());
        assert_eq!(fs::metadata(&output).unwrap().len(), report.output_bytes);
        assert!(output.exists());
        let error = convert(&request).unwrap_err();
        assert!(error.to_string().contains("output already exists"));
    }

    #[test]
    fn converts_a_board_with_a_different_flash_size() {
        let layout = Layout::new("g72x", BOARD_G72_NOR);
        let spl = payload(11, 5000);
        layout.write_image(&[("spl", "bootloader.aic", &spl)]);
        let output = layout.root.join("out/g72x.raw");
        fs::create_dir_all(output.parent().unwrap()).unwrap();
        let report = convert(&convert_request(&layout, &output)).unwrap();
        assert_eq!(report.platform, "g72x");
        assert_eq!(report.product, "demo48-nor");
        assert_eq!(report.flash_bytes, 2 * 1024 * 1024);
        assert_eq!(report.output_bytes, 2 * 1024 * 1024);
        assert_eq!(fs::metadata(&output).unwrap().len(), 2 * 1024 * 1024);
    }

    #[test]
    fn selects_the_geometry_declared_by_the_image() {
        let layout = Layout::with_organization("dual", BOARD_DUAL_NAND, Some(1));
        let spl = payload(12, 5000);
        layout.write_image(&[("spl", "bootloader.aic", &spl)]);
        let output = layout.root.join("out/dual.raw");
        fs::create_dir_all(output.parent().unwrap()).unwrap();
        let report = convert(&convert_request(&layout, &output)).unwrap();
        assert_eq!(report.page_size, Some(4096));
        assert_eq!(report.oob_size, Some(128)); // default for an unlisted OOB
        let expected = layout.device_size / 4096 * (4096 + 128);
        assert_eq!(report.output_bytes, expected);
        let bytes = fs::read(&output).unwrap();
        assert_eq!(bytes.len() as u64, expected);
        assert_eq!(&bytes[..4], b"AICP");
        assert_eq!(u16::from_le_bytes(bytes[8..10].try_into().unwrap()), 4096);
        assert_eq!(le_u32(&bytes, 4), 2); // one 4 KiB SPL page plus the table
        let raw_offset = 4096 + 128; // page 1 starts after page 0 and its OOB
        let first = spl.len().min(4096);
        assert_eq!(&bytes[raw_offset..raw_offset + first], &spl[..first]);
        // The SPL spans two pages: the second page follows its erased OOB.
        let second = &spl[first..];
        assert!(bytes[raw_offset + 4096..raw_offset + 4096 + 128]
            .iter()
            .all(|byte| *byte == 0xFF));
        assert_eq!(
            &bytes[raw_offset + 4096 + 128..raw_offset + 4096 + 128 + second.len()],
            second
        );
    }

    #[test]
    fn interleaves_erased_spare_bytes() {
        let path = std::env::temp_dir().join(format!(
            "aic-raw-image-packed-{}-{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::write(&path, vec![0x11u8; 4096]).unwrap();
        let mut bytes = Vec::new();
        {
            let mut out = scratch_file();
            let written = interleave_oob(&path, &mut out, Path::new("test.raw"), 2048, 64).unwrap();
            assert_eq!(written, 4096 + 2 * 64);
            let mut reader = out.try_clone().unwrap();
            reader.seek(SeekFrom::Start(0)).unwrap();
            reader.read_to_end(&mut bytes).unwrap();
        }
        let _ = fs::remove_file(path);
        assert_eq!(bytes.len(), 4096 + 2 * 64);
        assert!(bytes[2048..2112].iter().all(|byte| *byte == 0xFF));
        assert!(bytes[4160..4224].iter().all(|byte| *byte == 0xFF));
        assert_eq!(bytes[0], 0x11);
        assert_eq!(bytes[2112], 0x11);
    }
}
