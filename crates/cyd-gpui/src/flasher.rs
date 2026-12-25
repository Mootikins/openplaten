//! Pure-Rust native ESP32-S3 firmware flashing via `espflash` + `serialport`.
//!
//! Provides serial port discovery/prioritization, ESP-IDF `flasher_args.json` / `.bin` image plan
//! parsing with strict path-traversal rejection, auto-detection of local firmware builds, and
//! blocking flash execution emitting live [`FlashProgressEvent`] updates over an `mpsc` channel.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Component, Path, PathBuf};
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use espflash::connection::{Connection, ResetAfterOperation, ResetBeforeOperation};
use espflash::flasher::Flasher;
use espflash::image_format::Segment;
use espflash::target::ProgressCallbacks;
use serde::Deserialize;
use serialport::{SerialPortType, UsbPortInfo};

/// Espressif Systems USB Vendor ID (`0x303A`).
pub const VID_ESPRESSIF: u16 = 0x303A;

/// Espressif native USB Serial/JTAG Product ID (`0x1001`).
const PID_ESPRESSIF_USB_JTAG: u16 = 0x1001;

/// Silicon Labs `CP210x` USB-to-UART Bridge Vendor ID (`0x10C4`).
const VID_SILABS_CP210X: u16 = 0x10C4;

/// WCH `CH34x` USB-to-UART Bridge Vendor ID (`0x1A86`).
const VID_WCH_CH34X: u16 = 0x1A86;

/// Maximum permitted size of a single flash segment (16 MiB).
pub const MAX_SEGMENT_BYTES: usize = 16 * 1024 * 1024;

/// Default high-speed flashing baud rate.
pub const DEFAULT_FLASH_BAUD: u32 = 921_600;

/// Supported flashing baud rate quick-picks.
pub const FLASH_BAUD_OPTIONS: [u32; 2] = [460_800, 921_600];

/// Serial port discovered via OS enumeration, enriched with USB VID/PID classification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedSerialPort {
    pub port_name: String,
    pub label: String,
    pub vid: Option<u16>,
    pub pid: Option<u16>,
    pub is_espressif: bool,
}

/// Single binary segment scheduled to be written at `offset` in ESP32 flash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlashSegment {
    pub offset: u32,
    pub label: String,
    pub path: PathBuf,
    pub bytes: Vec<u8>,
}

/// Validated multi-segment (or single `.bin`) firmware flashing plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FirmwareImagePlan {
    pub title: String,
    pub source_path: PathBuf,
    pub segments: Vec<FlashSegment>,
    pub total_bytes: usize,
}

/// Live progress and handoff events streamed from the background flashing thread to GPUI.
#[derive(Debug, Clone)]
pub enum FlashProgressEvent {
    ReleasingHubSerial {
        device_id: String,
    },
    Connecting {
        port_name: String,
        baud: u32,
    },
    ChipDetected {
        chip: String,
        mac: Option<String>,
        flash_size: String,
    },
    SegmentStart {
        idx: usize,
        total: usize,
        label: String,
        offset: u32,
        size_bytes: usize,
    },
    SegmentProgress {
        idx: usize,
        total: usize,
        written: usize,
        total_bytes: usize,
    },
    Resetting,
    ReclaimingHubSerial {
        device_id: String,
    },
    Finished {
        total_bytes: usize,
        elapsed_ms: u64,
    },
    Failed {
        message: String,
    },
}

#[derive(Debug, Deserialize)]
struct FlasherArgsJson {
    #[serde(default)]
    flash_files: BTreeMap<String, String>,
}

/// Enumerate OS serial ports, labeling USB bridges clearly and sorting Espressif (`0x303A`)
/// first, then CP210x/CH34x (`0x10C4`/`0x1A86`), then alphabetical by port name.
#[must_use]
pub fn list_serial_ports() -> Vec<DetectedSerialPort> {
    let Ok(ports) = serialport::available_ports() else {
        return Vec::new();
    };

    let mut detected: Vec<DetectedSerialPort> = ports
        .into_iter()
        .map(|info| match info.port_type {
            SerialPortType::UsbPort(usb) => {
                let is_espressif = usb.vid == VID_ESPRESSIF;
                let label = format_usb_port_label(&info.port_name, &usb);
                DetectedSerialPort {
                    port_name: info.port_name,
                    label,
                    vid: Some(usb.vid),
                    pid: Some(usb.pid),
                    is_espressif,
                }
            }
            _ => DetectedSerialPort {
                label: info.port_name.clone(),
                port_name: info.port_name,
                vid: None,
                pid: None,
                is_espressif: false,
            },
        })
        .collect();

    sort_detected_ports(&mut detected);
    detected
}

/// Sort detected serial ports in-place: Espressif (`0x303A`) first, then CP210x/CH34x
/// (`0x10C4`/`0x1A86`), then alphabetical by port name.
pub fn sort_detected_ports(ports: &mut [DetectedSerialPort]) {
    ports.sort_by(|a, b| {
        port_priority(a)
            .cmp(&port_priority(b))
            .then_with(|| {
                a.port_name
                    .to_ascii_lowercase()
                    .cmp(&b.port_name.to_ascii_lowercase())
            })
            .then_with(|| a.port_name.cmp(&b.port_name))
    });
}

const fn port_priority(port: &DetectedSerialPort) -> u8 {
    if port.is_espressif || matches!(port.vid, Some(VID_ESPRESSIF)) {
        0
    } else if matches!(port.vid, Some(VID_SILABS_CP210X | VID_WCH_CH34X)) {
        1
    } else {
        2
    }
}

fn format_usb_port_label(port_name: &str, usb: &UsbPortInfo) -> String {
    match usb.vid {
        VID_ESPRESSIF => {
            if usb.pid == PID_ESPRESSIF_USB_JTAG {
                format!("{port_name} — ESP32-S3 USB JTAG")
            } else if let Some(prod) = clean_usb_product(usb.product.as_deref()) {
                format!("{port_name} — Espressif ({prod})")
            } else {
                format!(
                    "{port_name} — Espressif USB ({:04X}:{:04X})",
                    usb.vid, usb.pid
                )
            }
        }
        VID_SILABS_CP210X => format!("{port_name} — CP210x UART"),
        VID_WCH_CH34X => format!("{port_name} — CH34x UART"),
        _ => {
            if let Some(prod) = clean_usb_product(usb.product.as_deref()) {
                format!("{port_name} — {prod}")
            } else {
                format!("{port_name} — USB ({:04X}:{:04X})", usb.vid, usb.pid)
            }
        }
    }
}

fn clean_usb_product(product: Option<&str>) -> Option<&str> {
    product.map(str::trim).filter(|s| !s.is_empty())
}

/// Parse a firmware image plan from a build directory, `flasher_args.json`, or single `.bin` file.
pub fn load_firmware_plan(path: &Path) -> Result<FirmwareImagePlan, String> {
    if path.as_os_str().is_empty() {
        return Err(
            "Enter a path to flasher_args.json, a build directory, or a .bin file.".to_owned(),
        );
    }

    if path.is_dir() {
        let candidate = path.join("flasher_args.json");
        if candidate.is_file() {
            return load_flasher_args_plan(&candidate);
        }
        return Err(format!(
            "Directory '{}' does not contain flasher_args.json.",
            path.display()
        ));
    }

    let is_flasher_args = path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("flasher_args.json"));

    if is_flasher_args {
        return load_flasher_args_plan(path);
    }

    let is_bin = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("bin"));

    if is_bin {
        return load_single_bin_plan(path);
    }

    Err(format!(
        "Unsupported firmware file '{}': expected flasher_args.json, a build directory, or a .bin file.",
        path.display()
    ))
}

fn load_flasher_args_plan(args_path: &Path) -> Result<FirmwareImagePlan, String> {
    let raw = fs::read_to_string(args_path)
        .map_err(|err| format!("Failed to read '{}': {err}", args_path.display()))?;
    let parsed: FlasherArgsJson = serde_json::from_str(&raw)
        .map_err(|err| format!("Invalid JSON in '{}': {err}", args_path.display()))?;

    if parsed.flash_files.is_empty() {
        return Err(format!(
            "'{}' has an empty flash_files table.",
            args_path.display()
        ));
    }

    let base_dir = args_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let canon_base = fs::canonicalize(base_dir).ok();

    let mut segments = Vec::with_capacity(parsed.flash_files.len());
    for (offset_str, rel_path_str) in &parsed.flash_files {
        let offset = parse_flash_offset(offset_str)?;
        validate_relative_segment_path(rel_path_str)?;

        let seg_path = base_dir.join(rel_path_str);
        if let (Some(base_canon), Ok(seg_canon)) = (&canon_base, fs::canonicalize(&seg_path))
            && !seg_canon.starts_with(base_canon)
        {
            return Err(format!(
                "Segment path '{rel_path_str}' escapes build directory '{}'.",
                base_dir.display()
            ));
        }

        let bytes = read_bounded_segment_bytes(&seg_path)?;
        segments.push(FlashSegment {
            offset,
            label: rel_path_str.clone(),
            path: seg_path,
            bytes,
        });
    }

    segments.sort_by_key(|seg| seg.offset);
    let total_bytes: usize = segments.iter().map(|s| s.bytes.len()).sum();
    if segments.is_empty() || total_bytes == 0 {
        return Err("Firmware plan contains no flashable bytes.".to_owned());
    }

    let title = args_path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("flasher_args.json")
        .to_owned();

    Ok(FirmwareImagePlan {
        title,
        source_path: args_path.to_path_buf(),
        segments,
        total_bytes,
    })
}

fn load_single_bin_plan(bin_path: &Path) -> Result<FirmwareImagePlan, String> {
    let bytes = read_bounded_segment_bytes(bin_path)?;
    let total_bytes = bytes.len();
    let label = bin_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("firmware.bin")
        .to_owned();

    Ok(FirmwareImagePlan {
        title: label.clone(),
        source_path: bin_path.to_path_buf(),
        segments: vec![FlashSegment {
            offset: 0x0,
            label,
            path: bin_path.to_path_buf(),
            bytes,
        }],
        total_bytes,
    })
}

fn parse_flash_offset(raw: &str) -> Result<u32, String> {
    let trimmed = raw.trim();
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        u32::from_str_radix(hex, 16)
            .map_err(|err| format!("Invalid hex flash offset '{trimmed}': {err}"))
    } else {
        trimmed
            .parse::<u32>()
            .map_err(|err| format!("Invalid decimal flash offset '{trimmed}': {err}"))
    }
}

fn validate_relative_segment_path(rel_path: &str) -> Result<(), String> {
    let trimmed = rel_path.trim();
    if trimmed.is_empty() {
        return Err("Segment path in flasher_args.json cannot be empty.".to_owned());
    }
    if trimmed.starts_with('/') || trimmed.starts_with('\\') {
        return Err(format!(
            "Absolute segment path '{rel_path}' is not allowed in flasher_args.json."
        ));
    }
    if trimmed.split(['/', '\\']).any(|part| part == "..") {
        return Err(format!(
            "Path traversal segment '{rel_path}' is not allowed in flasher_args.json."
        ));
    }

    let path = Path::new(trimmed);
    if path.is_absolute() {
        return Err(format!(
            "Absolute segment path '{rel_path}' is not allowed in flasher_args.json."
        ));
    }
    for component in path.components() {
        match component {
            Component::Normal(_) | Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "Segment path '{rel_path}' escapes the firmware build directory."
                ));
            }
        }
    }
    Ok(())
}

fn read_bounded_segment_bytes(path: &Path) -> Result<Vec<u8>, String> {
    let meta = fs::metadata(path)
        .map_err(|err| format!("Missing firmware binary '{}': {err}", path.display()))?;
    if !meta.is_file() {
        return Err(format!(
            "Firmware binary '{}' is not a regular file.",
            path.display()
        ));
    }
    if meta.len() == 0 {
        return Err(format!("Firmware binary '{}' is empty.", path.display()));
    }
    if meta.len() > MAX_SEGMENT_BYTES as u64 {
        return Err(format!(
            "Firmware binary '{}' ({} bytes) exceeds 16 MiB limit.",
            path.display(),
            meta.len()
        ));
    }

    let bytes =
        fs::read(path).map_err(|err| format!("Failed to read '{}': {err}", path.display()))?;
    if bytes.is_empty() {
        return Err(format!("Firmware binary '{}' is empty.", path.display()));
    }
    if bytes.len() > MAX_SEGMENT_BYTES {
        return Err(format!(
            "Firmware binary '{}' ({} bytes) exceeds 16 MiB limit.",
            path.display(),
            bytes.len()
        ));
    }
    Ok(bytes)
}

/// Auto-detect existing local ESP-IDF firmware builds (`build_phase1b_usb`, `build_esp32s3`)
/// relative to the current working directory and up to 3 parent directories up.
#[must_use]
pub fn auto_detect_firmware_paths() -> Vec<PathBuf> {
    let Ok(cwd) = std::env::current_dir() else {
        return Vec::new();
    };
    auto_detect_firmware_paths_from(&cwd)
}

fn auto_detect_firmware_paths_from(start_dir: &Path) -> Vec<PathBuf> {
    const RELATIVE_CANDIDATES: [&str; 2] = [
        "firmware/build_phase1b_usb/flasher_args.json",
        "firmware/build_esp32s3/flasher_args.json",
    ];

    let mut found = Vec::new();
    let mut seen = HashSet::new();

    for ancestor in start_dir.ancestors().take(4) {
        for rel in RELATIVE_CANDIDATES {
            let candidate = ancestor.join(rel);
            if candidate.is_file() {
                let dedup_key = fs::canonicalize(&candidate).unwrap_or_else(|_| candidate.clone());
                if seen.insert(dedup_key) {
                    found.push(candidate);
                }
            }
        }
    }

    found
}

/// Short human-friendly label for a detected firmware build path (e.g. `build_phase1b_usb`).
#[must_use]
pub fn firmware_build_chip_label(path: &Path) -> String {
    let is_flasher_args = path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("flasher_args.json"));

    if is_flasher_args
        && let Some(dir_name) = path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
    {
        return dir_name.to_owned();
    }

    path.file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .map_or_else(|| path.display().to_string(), str::to_owned)
}

struct ChannelProgressCallbacks<'a> {
    plan_segments: &'a [FlashSegment],
    tx: &'a Sender<FlashProgressEvent>,
    next_idx: usize,
    current_idx: usize,
    current_chunks: usize,
    current_size_bytes: usize,
}

impl<'a> ChannelProgressCallbacks<'a> {
    fn new(plan_segments: &'a [FlashSegment], tx: &'a Sender<FlashProgressEvent>) -> Self {
        Self {
            plan_segments,
            tx,
            next_idx: 0,
            current_idx: 0,
            current_chunks: 1,
            current_size_bytes: 0,
        }
    }
}

impl ProgressCallbacks for ChannelProgressCallbacks<'_> {
    fn init(&mut self, addr: u32, total: usize) {
        let idx = self.next_idx;
        self.current_idx = idx;
        self.next_idx = self.next_idx.saturating_add(1);
        self.current_chunks = total.max(1);

        let (label, size_bytes) = self.plan_segments.get(idx).map_or_else(
            || (format!("0x{addr:08x}"), 0),
            |seg| (seg.label.clone(), seg.bytes.len()),
        );
        self.current_size_bytes = size_bytes;

        let total_segs = self.plan_segments.len();
        let _ = self.tx.send(FlashProgressEvent::SegmentStart {
            idx,
            total: total_segs,
            label,
            offset: addr,
            size_bytes,
        });
        let _ = self.tx.send(FlashProgressEvent::SegmentProgress {
            idx,
            total: total_segs,
            written: 0,
            total_bytes: size_bytes,
        });
    }

    fn update(&mut self, current: usize) {
        let total_segs = self.plan_segments.len();
        let written = if self.current_chunks == 0 {
            self.current_size_bytes
        } else {
            let scaled = (u128::from(current as u64) * u128::from(self.current_size_bytes as u64))
                / u128::from(self.current_chunks as u64);
            usize::try_from(scaled)
                .unwrap_or(self.current_size_bytes)
                .min(self.current_size_bytes)
        };
        let _ = self.tx.send(FlashProgressEvent::SegmentProgress {
            idx: self.current_idx,
            total: total_segs,
            written,
            total_bytes: self.current_size_bytes,
        });
    }

    fn verifying(&mut self) {}

    fn finish(&mut self, _skipped: bool) {
        let total_segs = self.plan_segments.len();
        let _ = self.tx.send(FlashProgressEvent::SegmentProgress {
            idx: self.current_idx,
            total: total_segs,
            written: self.current_size_bytes,
            total_bytes: self.current_size_bytes,
        });
        if self.current_idx.saturating_add(1) >= total_segs {
            let _ = self.tx.send(FlashProgressEvent::Resetting);
        }
    }
}

/// Blocking pure-Rust ESP32-S3 flashing operation using `espflash` + `serialport`.
///
/// Opens `port_name` at 115200 baud, connects with the RAM stub loader and upgrades to `baud`,
/// flashes all segments in `plan`, performs a hard reset, closes the serial handle cleanly,
/// and returns elapsed milliseconds. Panics are caught so callers can always reclaim Hub serial.
pub fn flash_firmware_blocking(
    port_name: &str,
    baud: u32,
    plan: &FirmwareImagePlan,
    tx: &Sender<FlashProgressEvent>,
) -> Result<u64, String> {
    match catch_unwind(AssertUnwindSafe(|| {
        flash_firmware_blocking_inner(port_name, baud, plan, tx)
    })) {
        Ok(res) => res,
        Err(payload) => {
            let msg = payload
                .downcast_ref::<&str>()
                .map(|s| (*s).to_owned())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "unexpected internal panic".to_owned());
            Err(format!("Flasher panicked cleanly: {msg}"))
        }
    }
}

fn flash_firmware_blocking_inner(
    port_name: &str,
    baud: u32,
    plan: &FirmwareImagePlan,
    tx: &Sender<FlashProgressEvent>,
) -> Result<u64, String> {
    let trimmed_port = port_name.trim();
    if trimmed_port.is_empty() {
        return Err("No serial port selected.".to_owned());
    }
    if plan.segments.is_empty() {
        return Err("Firmware plan contains no segments to flash.".to_owned());
    }

    let started = Instant::now();
    let _ = tx.send(FlashProgressEvent::Connecting {
        port_name: trimmed_port.to_owned(),
        baud,
    });

    let usb_info = lookup_usb_port_info(trimmed_port);
    let serial = serialport::new(trimmed_port, 115_200)
        .timeout(Duration::from_secs(3))
        .open_native()
        .map_err(|err| format_serial_open_error(trimmed_port, &err))?;

    let connection = Connection::new(
        serial,
        usb_info,
        ResetAfterOperation::HardReset,
        ResetBeforeOperation::DefaultReset,
        115_200,
    );

    let mut flasher = Flasher::connect(connection, true, false, false, None, Some(baud))
        .map_err(|err| format_espflash_error("connecting to ESP bootloader", &err))?;

    let (chip_str, mac, flash_size_str) = match flasher.device_info() {
        Ok(info) => (
            info.chip.to_string().to_ascii_uppercase(),
            info.mac_address,
            info.flash_size.to_string(),
        ),
        Err(_) => (
            flasher.chip().to_string().to_ascii_uppercase(),
            None,
            "Unknown".to_owned(),
        ),
    };
    let _ = tx.send(FlashProgressEvent::ChipDetected {
        chip: chip_str,
        mac,
        flash_size: flash_size_str,
    });

    let mut callbacks = ChannelProgressCallbacks::new(&plan.segments, tx);
    if let [single] = plan.segments.as_slice() {
        flasher
            .write_bin_to_flash(single.offset, &single.bytes, &mut callbacks)
            .map_err(|err| format_espflash_error("writing firmware image", &err))?;
    } else {
        let segments: Vec<Segment<'_>> = plan
            .segments
            .iter()
            .map(|seg| padded_flash_segment(seg.offset, &seg.bytes))
            .collect();
        flasher
            .write_bins_to_flash(&segments, &mut callbacks)
            .map_err(|err| format_espflash_error("writing firmware segments", &err))?;
    }

    // Explicitly close the OS serial handle before returning so cyd-hub can reclaim immediately.
    drop(flasher);

    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    Ok(elapsed_ms)
}

fn padded_flash_segment(offset: u32, data: &[u8]) -> Segment<'_> {
    let rem = data.len() % 4;
    if rem == 0 {
        Segment {
            addr: offset,
            data: Cow::Borrowed(data),
        }
    } else {
        let mut owned = Vec::with_capacity(data.len() + (4 - rem));
        owned.extend_from_slice(data);
        owned.extend(std::iter::repeat_n(0xFF, 4 - rem));
        Segment {
            addr: offset,
            data: Cow::Owned(owned),
        }
    }
}

fn lookup_usb_port_info(port_name: &str) -> UsbPortInfo {
    if let Ok(ports) = serialport::available_ports() {
        for port in ports {
            if port.port_name.eq_ignore_ascii_case(port_name)
                && let SerialPortType::UsbPort(usb) = port.port_type
            {
                return usb;
            }
        }
    }
    UsbPortInfo {
        vid: 0,
        pid: 0,
        serial_number: None,
        manufacturer: None,
        product: None,
    }
}

fn format_serial_open_error(port_name: &str, err: &serialport::Error) -> String {
    let detail = err.to_string();
    let lower = detail.to_ascii_lowercase();
    if lower.contains("access is denied")
        || lower.contains("permission")
        || lower.contains("busy")
        || lower.contains("in use")
    {
        format!(
            "Failed to open {port_name}: {detail}. Close any other serial monitor or wait for cyd-hub to release the port."
        )
    } else {
        format!(
            "Failed to open {port_name}: {detail}. Verify the USB cable is connected and click Scan Ports."
        )
    }
}

fn format_espflash_error(stage: &str, err: &espflash::Error) -> String {
    let detail = err.to_string();
    let lower = detail.to_ascii_lowercase();
    if stage.contains("connecting")
        || lower.contains("failed to connect")
        || lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("wrong boot mode")
        || lower.contains("no sync")
    {
        format!(
            "Error {stage}: {detail}. Hold BOOT while plugging USB if board did not auto-reset."
        )
    } else {
        format!("Error {stage}: {detail}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempTestDir {
        path: PathBuf,
    }

    impl TempTestDir {
        fn new(tag: &str) -> Self {
            let n = TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "cyd_gpui_flasher_test_{}_{}_{}",
                std::process::id(),
                tag,
                n
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("create temp test dir");
            Self { path: dir }
        }
    }

    impl Drop for TempTestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn load_firmware_plan_parses_flasher_args_sorted_by_offset() {
        let tmp = TempTestDir::new("args");
        fs::create_dir_all(tmp.path.join("bootloader")).expect("mkdir bootloader");
        fs::create_dir_all(tmp.path.join("partition_table")).expect("mkdir partition_table");

        fs::write(tmp.path.join("bootloader/bootloader.bin"), vec![0xAA; 128]).expect("write bl");
        fs::write(tmp.path.join("cyd_deck.bin"), vec![0xBB; 512]).expect("write app");
        fs::write(
            tmp.path.join("partition_table/partition-table.bin"),
            vec![0xCC; 64],
        )
        .expect("write pt");
        fs::write(tmp.path.join("ota_data_initial.bin"), vec![0xDD; 32]).expect("write ota");

        let args_path = tmp.path.join("flasher_args.json");
        fs::write(
            &args_path,
            r#"{
                "flash_files": {
                    "0x20000": "cyd_deck.bin",
                    "0x0": "bootloader/bootloader.bin",
                    "0x19000": "ota_data_initial.bin",
                    "0x8000": "partition_table/partition-table.bin"
                }
            }"#,
        )
        .expect("write flasher_args.json");

        // Loading either the directory or flasher_args.json directly should produce the same sorted plan.
        let plan = load_firmware_plan(&tmp.path).expect("load plan from directory");
        assert_eq!(plan.segments.len(), 4);
        assert_eq!(plan.segments[0].offset, 0x0);
        assert_eq!(plan.segments[0].bytes.len(), 128);
        assert_eq!(plan.segments[1].offset, 0x8000);
        assert_eq!(plan.segments[1].bytes.len(), 64);
        assert_eq!(plan.segments[2].offset, 0x19000);
        assert_eq!(plan.segments[2].bytes.len(), 32);
        assert_eq!(plan.segments[3].offset, 0x20000);
        assert_eq!(plan.segments[3].bytes.len(), 512);
        assert_eq!(plan.total_bytes, 128 + 64 + 32 + 512);
        assert_eq!(plan.source_path, args_path);
    }

    #[test]
    fn load_firmware_plan_rejects_parent_dir_traversal() {
        let tmp = TempTestDir::new("traversal");
        let build_dir = tmp.path.join("build");
        fs::create_dir_all(&build_dir).expect("mkdir build");
        fs::write(tmp.path.join("escape.bin"), vec![0x11; 32]).expect("write escaped bin");

        let args_path = build_dir.join("flasher_args.json");
        fs::write(
            &args_path,
            r#"{
                "flash_files": {
                    "0x0": "../escape.bin"
                }
            }"#,
        )
        .expect("write flasher_args.json");

        let err = load_firmware_plan(&args_path).expect_err("must reject ../escape.bin");
        assert!(
            err.to_ascii_lowercase().contains("traversal")
                || err.to_ascii_lowercase().contains("escapes"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn load_firmware_plan_loads_single_bin_at_offset_zero() {
        let tmp = TempTestDir::new("single_bin");
        let bin_path = tmp.path.join("merged_firmware.bin");
        fs::write(&bin_path, vec![0x5A; 256]).expect("write merged bin");

        let plan = load_firmware_plan(&bin_path).expect("load single .bin");
        assert_eq!(plan.title, "merged_firmware.bin");
        assert_eq!(plan.segments.len(), 1);
        assert_eq!(plan.segments[0].offset, 0x0);
        assert_eq!(plan.segments[0].label, "merged_firmware.bin");
        assert_eq!(plan.segments[0].bytes.len(), 256);
        assert_eq!(plan.total_bytes, 256);
    }

    #[test]
    fn sort_detected_ports_prioritizes_espressif_then_usb_uart_then_alpha() {
        let mut ports = vec![
            DetectedSerialPort {
                port_name: "COM12".to_owned(),
                label: "COM12".to_owned(),
                vid: None,
                pid: None,
                is_espressif: false,
            },
            DetectedSerialPort {
                port_name: "COM4".to_owned(),
                label: "COM4 — CH34x UART".to_owned(),
                vid: Some(VID_WCH_CH34X),
                pid: Some(0x7523),
                is_espressif: false,
            },
            DetectedSerialPort {
                port_name: "COM9".to_owned(),
                label: "COM9 — ESP32-S3 USB JTAG".to_owned(),
                vid: Some(VID_ESPRESSIF),
                pid: Some(PID_ESPRESSIF_USB_JTAG),
                is_espressif: true,
            },
            DetectedSerialPort {
                port_name: "COM3".to_owned(),
                label: "COM3 — CP210x UART".to_owned(),
                vid: Some(VID_SILABS_CP210X),
                pid: Some(0xEA60),
                is_espressif: false,
            },
            DetectedSerialPort {
                port_name: "COM1".to_owned(),
                label: "COM1".to_owned(),
                vid: None,
                pid: None,
                is_espressif: false,
            },
        ];

        sort_detected_ports(&mut ports);

        let ordered: Vec<&str> = ports.iter().map(|p| p.port_name.as_str()).collect();
        assert_eq!(ordered, vec!["COM9", "COM3", "COM4", "COM1", "COM12"]);
    }
}
