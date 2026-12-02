pub mod platform;
pub mod unattend;
pub mod windows_iso;

pub use unattend::{WindowsEdition, WindowsUnattendConfig};

use anyhow::{Context, Result};
use bzip2_rs::DecoderReader as Bz2Decoder;
use flate2::read::MultiGzDecoder;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{BufRead, BufReader, Cursor, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const CHUNK_SIZE: usize = 4 * 1024 * 1024; // 4 MB high-throughput burst block size
const SECTOR_ALIGN: usize = 4096;
const MAX_IO_RETRIES: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PartitionScheme {
    Auto,
    Gpt,
    Mbr,
}

impl PartitionScheme {
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto (Recommended)",
            Self::Gpt => "GPT (UEFI)",
            Self::Mbr => "MBR (BIOS / UEFI-CSM)",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VerifyMode {
    Fast,
    Full,
    None,
}

impl VerifyMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Fast => "Fast (Boot + 32 Samples)",
            Self::Full => "Full (100% Read-Back)",
            Self::None => "Off (Write Only)",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsbDrive {
    pub id: String,
    pub model: String,
    pub size_bytes: u64,
    pub raw_device_path: PathBuf,
    pub bus: String,
    pub is_system: bool,
    pub is_virtual: bool,
}

#[derive(Debug, Clone)]
pub struct ImageMetadata {
    pub file_size: u64,
    pub compression: &'static str,
    pub is_compressed: bool,
    pub is_windows_udf_iso: bool,
    pub scheme: String,
    pub warning: Option<String>,
}

#[derive(Debug, Clone)]
pub struct FlashProgress<'a> {
    pub phase: &'a str,
    pub bytes_processed: u64,
    pub total_bytes: u64,
    pub speed_mbps: f64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlashOutcome {
    pub stream_sha256: String,
    pub source_file_sha256: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CompressionKind {
    None,
    Gzip,
    Bzip2,
    Xz,
    Zstd,
}

impl CompressionKind {
    fn from_path(path: &Path) -> Self {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        match ext.as_str() {
            "gz" | "gzip" | "tgz" => Self::Gzip,
            "bz2" | "bzip2" | "tbz2" => Self::Bzip2,
            "xz" | "lzma" | "txz" => Self::Xz,
            "zst" | "zstd" => Self::Zstd,
            _ => Self::None,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::None => "Direct 4 MB Burst Stream",
            Self::Gzip => "On-the-Fly Multi-GZIP Stream",
            Self::Bzip2 => "On-the-Fly BZip2 (.bz2) Stream",
            Self::Xz => "On-the-Fly Multi-Stream XZ / LZMA2",
            Self::Zstd => "On-the-Fly Zstandard (.zst) Stream",
        }
    }
}

struct CountingReader<R> {
    inner: R,
    bytes_read: Arc<AtomicU64>,
    raw_hasher: Option<Arc<Mutex<Sha256>>>,
}

impl<R: Read> Read for CountingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.bytes_read.fetch_add(n as u64, Ordering::Relaxed);
            if let Some(hasher) = &self.raw_hasher {
                if let Ok(mut guard) = hasher.lock() {
                    guard.update(&buf[..n]);
                }
            }
        }
        Ok(n)
    }
}

struct PipeWriter {
    tx: SyncSender<std::io::Result<Vec<u8>>>,
}

impl Write for PipeWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.tx.send(Ok(buf.to_vec())).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::BrokenPipe, "Decompression pipe closed")
        })?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct PipeReader {
    rx: Receiver<std::io::Result<Vec<u8>>>,
    current: Cursor<Vec<u8>>,
}

impl Read for PipeReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.current.position() < self.current.get_ref().len() as u64 {
            return self.current.read(buf);
        }
        match self.rx.recv() {
            Ok(Ok(chunk)) => {
                self.current = Cursor::new(chunk);
                self.current.read(buf)
            }
            Ok(Err(e)) => Err(e),
            Err(_) => Ok(0),
        }
    }
}

struct DeviceCleanupGuard {
    device: Option<File>,
}

impl Drop for DeviceCleanupGuard {
    fn drop(&mut self) {
        platform::finish_device(self.device.take());
    }
}

pub fn list_safe_usb_drives(allow_virtual: bool) -> Result<Vec<UsbDrive>> {
    platform::list_safe_usb_drives(allow_virtual)
}

pub fn is_image_on_drive(image_path: &Path, drive: &UsbDrive) -> bool {
    platform::is_path_on_drive(image_path, drive)
}

pub fn eject_drive(drive: &UsbDrive) -> Result<()> {
    platform::eject_drive(drive)
}

pub fn image_file_size(path: &Path) -> Result<u64> {
    let file = platform::open_user_file(path)
        .with_context(|| format!("Failed to open image file: {}", path.display()))?;
    Ok(file.metadata()?.len())
}

pub fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(crate) fn sha256_hex(hasher: Sha256) -> String {
    let bytes: [u8; 32] = hasher.finalize().into();
    let mut out = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(out, "{:02x}", b);
    }
    out
}

pub fn normalize_sha256_input(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let cleaned = trimmed
        .strip_prefix("SHA256:")
        .or_else(|| trimmed.strip_prefix("sha256:"))
        .or_else(|| trimmed.strip_prefix("SHA-256:"))
        .or_else(|| trimmed.strip_prefix("sha-256:"))
        .unwrap_or(trimmed)
        .trim();
    let token = cleaned.split_whitespace().next().unwrap_or("");
    Some(token.to_ascii_lowercase())
}

pub fn reset_and_format_drive(drive: &UsbDrive, label: &str) -> Result<()> {
    reset_and_format_drive_with_scheme(drive, label, PartitionScheme::Auto)
}

pub fn reset_and_format_drive_with_scheme(
    drive: &UsbDrive,
    label: &str,
    scheme: PartitionScheme,
) -> Result<()> {
    platform::unmount_drive(drive)?;
    {
        let raw_file = platform::open_raw_device(drive)?;
        let mut guard = DeviceCleanupGuard {
            device: Some(raw_file),
        };
        let device = guard.device.as_mut().unwrap();

        wipe_stale_backup_gpt(device, drive.size_bytes);
        let zeros = vec![0u8; 2 * 1024 * 1024];
        let _ = device.seek(SeekFrom::Start(0));
        let _ = device.write_all(&zeros);
        let _ = platform::prepare_for_verify(device);
    }
    platform::format_drive_exfat(drive, label, scheme)
}

pub fn compute_image_sha256<F>(
    image_path: &Path,
    cancel_flag: Option<&AtomicBool>,
    mut on_progress: F,
) -> Result<String>
where
    F: FnMut(FlashProgress),
{
    let file = platform::open_user_file(image_path)
        .with_context(|| format!("Failed to open image file: {}", image_path.display()))?;
    let total_bytes = file.metadata()?.len().max(1);
    let mut reader = BufReader::with_capacity(CHUNK_SIZE, file);
    let mut buf = vec![0u8; CHUNK_SIZE];
    let mut hasher = Sha256::new();
    let mut processed: u64 = 0;
    let start = Instant::now();

    loop {
        if let Some(flag) = cancel_flag {
            if flag.load(Ordering::Relaxed) {
                anyhow::bail!("Hash calculation cancelled by user");
            }
        }
        let n = read_full_chunk(&mut reader, &mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        processed += n as u64;
        let elapsed = start.elapsed().as_secs_f64().max(0.001);
        let speed_mbps = (processed as f64 / (1024.0 * 1024.0)) / elapsed;
        on_progress(FlashProgress {
            phase: "Computing file SHA-256...",
            bytes_processed: processed,
            total_bytes,
            speed_mbps,
        });
    }

    Ok(sha256_hex(hasher))
}

fn open_decompressed_stream<R: Read + Send + 'static>(
    reader: R,
    kind: CompressionKind,
) -> Result<Box<dyn Read>> {
    match kind {
        CompressionKind::None => Ok(Box::new(reader)),
        CompressionKind::Gzip => Ok(Box::new(MultiGzDecoder::new(reader))),
        CompressionKind::Bzip2 => Ok(Box::new(Bz2Decoder::new(reader))),
        CompressionKind::Zstd => {
            let dec = ruzstd::decoding::StreamingDecoder::new(reader).map_err(|e| {
                anyhow::anyhow!("Failed to initialize Zstandard (.zst) decoder: {}", e)
            })?;
            Ok(Box::new(dec))
        }
        CompressionKind::Xz => {
            let (tx, rx) = mpsc::sync_channel(8);
            thread::spawn(move || {
                let mut buf_reader = BufReader::with_capacity(512 * 1024, reader);
                let mut writer = PipeWriter { tx: tx.clone() };
                let is_lzma_alone = match buf_reader.fill_buf() {
                    Ok(b) if b.len() >= 6 => &b[0..6] != b"\xFD7zXZ\x00",
                    _ => false,
                };

                if is_lzma_alone {
                    if let Err(e) = lzma_rs::lzma_decompress(&mut buf_reader, &mut writer) {
                        let msg = e.to_string().to_ascii_lowercase();
                        if !msg.contains("decompression pipe closed")
                            && !msg.contains("brokenpipe")
                            && !msg.contains("broken pipe")
                        {
                            let _ = tx.send(Err(std::io::Error::new(
                                std::io::ErrorKind::InvalidData,
                                format!("LZMA stream decompression failed: {}", e),
                            )));
                        }
                    }
                } else {
                    loop {
                        let has_more = loop {
                            match buf_reader.fill_buf() {
                                Ok([]) => break Ok(false),
                                Ok(buf) => {
                                    let pad_zeros = buf.iter().take_while(|&&b| b == 0).count();
                                    if pad_zeros > 0 {
                                        buf_reader.consume(pad_zeros);
                                    } else {
                                        break Ok(true);
                                    }
                                }
                                Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => {
                                    continue
                                }
                                Err(e) => break Err(e),
                            }
                        };

                        match has_more {
                            Ok(false) => break,
                            Err(e) => {
                                let _ = tx.send(Err(e));
                                break;
                            }
                            Ok(true) => {
                                match lzma_rs::xz_decompress(&mut buf_reader, &mut writer) {
                                    Ok(()) => break,
                                    Err(lzma_rs::error::Error::XzError(ref m))
                                        if m.contains("Unexpected data after last XZ block") =>
                                    {
                                        // lzma-rs 0.3 returns this after validating the stream footer
                                        // without consuming the next stream or padding; continue loop.
                                        continue;
                                    }
                                    Err(e) => {
                                        let msg = e.to_string().to_ascii_lowercase();
                                        if !msg.contains("decompression pipe closed")
                                            && !msg.contains("brokenpipe")
                                            && !msg.contains("broken pipe")
                                        {
                                            let _ = tx.send(Err(std::io::Error::new(
                                                std::io::ErrorKind::InvalidData,
                                                format!("XZ stream decompression failed: {}", e),
                                            )));
                                        }
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
            });
            Ok(Box::new(PipeReader {
                rx,
                current: Cursor::new(Vec::new()),
            }))
        }
    }
}

pub fn inspect_image(image_path: &Path) -> Result<ImageMetadata> {
    let mut file = platform::open_user_file(image_path)
        .with_context(|| format!("Failed to open image: {}", image_path.display()))?;
    let file_size = file.metadata()?.len();
    let kind = CompressionKind::from_path(image_path);

    let mut has_koly_trailer = false;
    if kind == CompressionKind::None && file_size >= 512 {
        let mut trailer = [0u8; 512];
        if file.seek(SeekFrom::End(-512)).is_ok() && file.read_exact(&mut trailer).is_ok() {
            has_koly_trailer = &trailer[0..4] == b"koly";
        }
        let _ = file.seek(SeekFrom::Start(0));
    }

    let mut stream = open_decompressed_stream(file, kind)?;
    let mut header = vec![0u8; 65536];
    let (n, stream_err) = match read_full_chunk(&mut stream, &mut header) {
        Ok(bytes) => (bytes, None),
        Err(e) => (0, Some(e.to_string())),
    };
    drop(stream);

    let has_mbr_sig = n >= 512 && header[510] == 0x55 && header[511] == 0xAA;
    let has_gpt_sig = n >= 520 && &header[512..520] == b"EFI PART";
    let has_apm_sig = n >= 514 && (&header[512..514] == b"PM" || &header[0..2] == b"ER");

    let mut has_iso_or_udf = false;
    let mut has_udf_bridge = false;
    for offset in [0x8001usize, 0x8801usize, 0x9001usize, 0x9801usize] {
        if n >= offset + 5 {
            let sig = &header[offset..offset + 5];
            if sig == b"CD001" || sig == b"BEA01" || sig == b"NSR02" || sig == b"NSR03" {
                has_iso_or_udf = true;
            }
            if sig == b"NSR02" || sig == b"NSR03" || sig == b"BEA01" {
                has_udf_bridge = true;
            }
        }
    }

    let header_ascii = if n >= 0x8400 {
        String::from_utf8_lossy(&header[0x8000..n]).to_ascii_uppercase()
    } else {
        String::new()
    };
    let looks_like_windows_pvd = header_ascii.contains("MICROSOFT")
        || header_ascii.contains("WINDOWS")
        || header_ascii.contains("CCCOMA")
        || header_ascii.contains("ESD-ISO")
        || header_ascii.contains("CDIMAGE")
        || header_ascii.contains("OSCDIMG");

    let is_windows_udf_iso = kind == CompressionKind::None
        && has_iso_or_udf
        && (has_udf_bridge || looks_like_windows_pvd)
        && !has_gpt_sig;

    let (scheme, warning) = if let Some(err_msg) = stream_err {
        (
            "Unreadable / Corrupt Compressed Image".to_string(),
            Some(format!("Failed to decompress image header: {}", err_msg)),
        )
    } else if is_windows_udf_iso {
        (
            "Windows 10/11 UDF Installer (Auto-UEFI Builder)".to_string(),
            None,
        )
    } else if has_iso_or_udf && has_mbr_sig && has_gpt_sig {
        ("ISOHybrid (MBR + GPT + ISO9660)".to_string(), None)
    } else if has_iso_or_udf && has_mbr_sig {
        ("ISOHybrid Bootable Image (MBR + ISO9660)".to_string(), None)
    } else if has_gpt_sig {
        ("Bootable GPT Disk Image".to_string(), None)
    } else if has_mbr_sig {
        ("Bootable MBR Disk Image".to_string(), None)
    } else if has_apm_sig {
        ("Apple Partition Map Image".to_string(), None)
    } else if has_koly_trailer {
        (
            "Compressed Apple UDIF (.dmg) Container".to_string(),
            Some(
                "This .dmg uses Apple UDIF compression ('koly' trailer) rather than a raw sector layout."
                    .to_string(),
            ),
        )
    } else {
        (
            "Raw Sector Image (No 0x55AA Boot Marker)".to_string(),
            Some(
                "No standard MBR (0x55AA) or GPT partition signature found in Sector 0."
                    .to_string(),
            ),
        )
    };

    Ok(ImageMetadata {
        file_size,
        compression: kind.label(),
        is_compressed: kind != CompressionKind::None,
        is_windows_udf_iso,
        scheme,
        warning,
    })
}

fn read_full_chunk<R: Read + ?Sized>(reader: &mut R, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut total = 0;
    while total < buf.len() {
        match reader.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(total)
}

fn write_chunk_with_retry(
    device: &mut File,
    offset: u64,
    data: &[u8],
    cancel_flag: Option<&AtomicBool>,
) -> Result<()> {
    let mut attempt = 0;
    loop {
        if let Some(flag) = cancel_flag {
            if flag.load(Ordering::Relaxed) {
                anyhow::bail!("Operation cancelled by user");
            }
        }

        match device.write_all(data) {
            Ok(()) => return Ok(()),
            Err(e) => {
                attempt += 1;
                if attempt > MAX_IO_RETRIES {
                    return Err(e).with_context(|| {
                        format!(
                            "Failed writing to raw device at offset {} after {} retries",
                            offset, MAX_IO_RETRIES
                        )
                    });
                }
                let backoff_ms = 120 * (1u64 << (attempt - 1));
                thread::sleep(Duration::from_millis(backoff_ms));
                let _ = device.seek(SeekFrom::Start(offset));
            }
        }
    }
}

fn read_chunk_with_retry(
    device: &mut File,
    offset: u64,
    buf: &mut [u8],
    cancel_flag: Option<&AtomicBool>,
) -> Result<usize> {
    let mut attempt = 0;
    loop {
        if let Some(flag) = cancel_flag {
            if flag.load(Ordering::Relaxed) {
                anyhow::bail!("Verification cancelled by user");
            }
        }

        match read_full_chunk(device, buf) {
            Ok(n) => return Ok(n),
            Err(e) => {
                attempt += 1;
                if attempt > MAX_IO_RETRIES {
                    return Err(e).with_context(|| {
                        format!(
                            "Failed reading back from raw device at offset {} after {} retries",
                            offset, MAX_IO_RETRIES
                        )
                    });
                }
                let backoff_ms = 120 * (1u64 << (attempt - 1));
                thread::sleep(Duration::from_millis(backoff_ms));
                let _ = device.seek(SeekFrom::Start(offset));
            }
        }
    }
}

fn wipe_stale_backup_gpt(device: &mut File, drive_size: u64) {
    let wipe_len: u64 = 65536;
    if drive_size > CHUNK_SIZE as u64 * 2 {
        let aligned_end = drive_size & !((SECTOR_ALIGN as u64) - 1);
        if aligned_end > wipe_len {
            let tail_offset = aligned_end - wipe_len;
            let zeros = vec![0u8; wipe_len as usize];
            if device.seek(SeekFrom::Start(tail_offset)).is_ok() {
                let _ = device.write_all(&zeros);
            }
            let _ = device.seek(SeekFrom::Start(0));
        }
    }
}

pub fn flash_and_verify<F>(
    image_path: &Path,
    drive: &UsbDrive,
    cancel_flag: Option<&AtomicBool>,
    on_progress: F,
) -> Result<String>
where
    F: FnMut(FlashProgress),
{
    flash_and_verify_with_options(
        image_path,
        drive,
        PartitionScheme::Auto,
        VerifyMode::Fast,
        cancel_flag,
        on_progress,
    )
}

pub fn flash_and_verify_with_scheme<F>(
    image_path: &Path,
    drive: &UsbDrive,
    scheme: PartitionScheme,
    cancel_flag: Option<&AtomicBool>,
    on_progress: F,
) -> Result<String>
where
    F: FnMut(FlashProgress),
{
    flash_and_verify_with_options(
        image_path,
        drive,
        scheme,
        VerifyMode::Fast,
        cancel_flag,
        on_progress,
    )
}

pub fn flash_and_verify_with_options<F>(
    image_path: &Path,
    drive: &UsbDrive,
    scheme: PartitionScheme,
    verify_mode: VerifyMode,
    cancel_flag: Option<&AtomicBool>,
    on_progress: F,
) -> Result<String>
where
    F: FnMut(FlashProgress),
{
    flash_and_verify_with_unattend(
        image_path,
        drive,
        scheme,
        verify_mode,
        None,
        cancel_flag,
        on_progress,
    )
}

pub fn flash_and_verify_with_unattend<F>(
    image_path: &Path,
    drive: &UsbDrive,
    scheme: PartitionScheme,
    verify_mode: VerifyMode,
    unattend: Option<&WindowsUnattendConfig>,
    cancel_flag: Option<&AtomicBool>,
    on_progress: F,
) -> Result<String>
where
    F: FnMut(FlashProgress),
{
    let outcome = flash_and_verify_detailed(
        image_path,
        drive,
        scheme,
        verify_mode,
        unattend,
        None,
        cancel_flag,
        on_progress,
    )?;
    Ok(outcome.stream_sha256)
}

#[allow(clippy::too_many_arguments)]
pub fn flash_and_verify_detailed<F>(
    image_path: &Path,
    drive: &UsbDrive,
    scheme: PartitionScheme,
    verify_mode: VerifyMode,
    unattend: Option<&WindowsUnattendConfig>,
    expected_sha256: Option<&str>,
    cancel_flag: Option<&AtomicBool>,
    mut on_progress: F,
) -> Result<FlashOutcome>
where
    F: FnMut(FlashProgress),
{
    if is_image_on_drive(image_path, drive) {
        anyhow::bail!(
            "Safety lock: The selected image file resides on the target USB drive ({}). Copy the image to your internal disk first.",
            drive.id
        );
    }

    let expected_norm = expected_sha256.and_then(normalize_sha256_input);

    if let Ok(meta) = inspect_image(image_path) {
        if meta.is_windows_udf_iso {
            let mut verified_iso_hash = None;
            if let Some(exp) = &expected_norm {
                let actual_iso_hash =
                    compute_image_sha256(image_path, cancel_flag, &mut on_progress)?;
                if &actual_iso_hash != exp {
                    anyhow::bail!(
                        "Expected SHA-256 mismatch! Expected: {}, Source ISO: {}",
                        exp,
                        actual_iso_hash
                    );
                }
                verified_iso_hash = Some(actual_iso_hash);
            }
            let xml_opt = unattend
                .filter(|u| u.should_inject_unattend())
                .map(|u| u.generate_xml());
            let stream_sha256 = windows_iso::flash_windows_iso_to_usb(
                image_path,
                drive,
                scheme,
                verify_mode,
                xml_opt.as_deref(),
                cancel_flag,
                on_progress,
            )?;
            return Ok(FlashOutcome {
                stream_sha256,
                source_file_sha256: verified_iso_hash,
            });
        }
    }

    let img_file = platform::open_user_file(image_path)
        .with_context(|| format!("Failed to open image file: {}", image_path.display()))?;
    let file_len = img_file.metadata()?.len().max(1);
    let kind = CompressionKind::from_path(image_path);
    let is_compressed = kind != CompressionKind::None;

    if !is_compressed && file_len > drive.size_bytes {
        anyhow::bail!(
            "Image size ({} bytes) exceeds target USB drive capacity ({} bytes)",
            file_len,
            drive.size_bytes
        );
    }

    platform::unmount_drive(drive)?;

    let raw_file = platform::open_raw_device(drive)?;
    let mut guard = DeviceCleanupGuard {
        device: Some(raw_file),
    };
    let device = guard.device.as_mut().unwrap();

    wipe_stale_backup_gpt(device, drive.size_bytes);

    let compressed_pos = Arc::new(AtomicU64::new(0));
    let raw_hasher = if is_compressed {
        Some(Arc::new(Mutex::new(Sha256::new())))
    } else {
        None
    };
    let counting_file = CountingReader {
        inner: img_file,
        bytes_read: Arc::clone(&compressed_pos),
        raw_hasher: raw_hasher.clone(),
    };

    let mut reader = open_decompressed_stream(counting_file, kind)?;

    let stream_sha256 = flash_stream_to_device(
        &mut reader,
        device,
        drive.size_bytes,
        file_len,
        is_compressed,
        &compressed_pos,
        verify_mode,
        cancel_flag,
        platform::prepare_for_verify,
        &mut on_progress,
    )?;

    let source_file_sha256 = if let Some(rh) = raw_hasher {
        // Drop reader first so any background decompression thread finishes reading counting_file
        drop(reader);
        rh.lock().ok().map(|h| sha256_hex(h.clone()))
    } else {
        Some(stream_sha256.clone())
    };

    if let Some(exp) = &expected_norm {
        let matches_stream = &stream_sha256 == exp;
        let matches_source = source_file_sha256.as_deref() == Some(exp.as_str());
        if !matches_stream && !matches_source {
            anyhow::bail!(
                "Expected SHA-256 mismatch! Expected: {}, Flashed: {}",
                exp,
                stream_sha256
            );
        }
    }

    Ok(FlashOutcome {
        stream_sha256,
        source_file_sha256,
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn flash_stream_to_device<R, F, FlushFn>(
    reader: &mut R,
    device: &mut File,
    drive_size_bytes: u64,
    file_len: u64,
    is_compressed: bool,
    compressed_pos: &AtomicU64,
    verify_mode: VerifyMode,
    cancel_flag: Option<&AtomicBool>,
    mut flush_fn: FlushFn,
    on_progress: &mut F,
) -> Result<String>
where
    R: Read + ?Sized,
    F: FnMut(FlashProgress),
    FlushFn: FnMut(&mut File) -> Result<()>,
{
    let mut buf = vec![0u8; CHUNK_SIZE];
    let mut full_source_hasher = Sha256::new();
    let mut tail_source_hasher = Sha256::new();
    let mut total_written: u64 = 0;
    let write_start = Instant::now();

    let mut deferred_first_chunk: Option<Vec<u8>> = None;
    let mut is_first_chunk = true;

    let sample_stride: u64 = (file_len / 32).max(CHUNK_SIZE as u64) & !((CHUNK_SIZE as u64) - 1);
    let mut next_sample_offset: u64 = CHUNK_SIZE as u64;
    let mut fast_samples: Vec<(u64, usize, [u8; 32])> = Vec::with_capacity(34);

    loop {
        if let Some(flag) = cancel_flag {
            if flag.load(Ordering::Relaxed) {
                anyhow::bail!("Operation cancelled by user");
            }
        }

        let n = read_full_chunk(reader, &mut buf)
            .context("Failed while reading source image stream")?;
        if n == 0 {
            break;
        }

        if total_written + (n as u64) > drive_size_bytes {
            anyhow::bail!(
                "Decompressed image stream exceeds target USB drive capacity ({} bytes)",
                drive_size_bytes
            );
        }

        full_source_hasher.update(&buf[..n]);

        if is_first_chunk && n == CHUNK_SIZE {
            is_first_chunk = false;
            deferred_first_chunk = Some(buf[..n].to_vec());
            let zero_sector_block = vec![0u8; CHUNK_SIZE];
            write_chunk_with_retry(device, 0, &zero_sector_block, cancel_flag)?;
        } else {
            is_first_chunk = false;
            if verify_mode == VerifyMode::Full {
                tail_source_hasher.update(&buf[..n]);
            } else if verify_mode == VerifyMode::Fast
                && (total_written >= next_sample_offset || n < CHUNK_SIZE)
                && fast_samples.len() < 34
            {
                let sample_len = n.min(65536) & !(SECTOR_ALIGN - 1);
                if sample_len >= SECTOR_ALIGN {
                    let mut sh = Sha256::new();
                    sh.update(&buf[..sample_len]);
                    fast_samples.push((total_written, sample_len, sh.finalize().into()));
                    next_sample_offset = total_written + sample_stride.max(CHUNK_SIZE as u64);
                }
            }

            let write_len = if n % SECTOR_ALIGN != 0 {
                let aligned = (n + SECTOR_ALIGN - 1) & !(SECTOR_ALIGN - 1);
                buf[n..aligned].fill(0);
                aligned
            } else {
                n
            };

            write_chunk_with_retry(device, total_written, &buf[..write_len], cancel_flag)?;
        }

        total_written += n as u64;
        let elapsed = write_start.elapsed().as_secs_f64().max(0.001);
        let speed_mbps = (total_written as f64 / (1024.0 * 1024.0)) / elapsed;

        let est_total = if is_compressed {
            let comp_read = compressed_pos.load(Ordering::Relaxed).max(1);
            let ratio = (comp_read as f64 / file_len as f64).clamp(0.01, 1.0);
            ((total_written as f64) / ratio).round() as u64
        } else {
            file_len
        };

        on_progress(FlashProgress {
            phase: "Phase 1/2: Streaming 4 MB raw blocks...",
            bytes_processed: total_written,
            total_bytes: est_total.max(total_written),
            speed_mbps,
        });
    }

    if total_written == 0 {
        anyhow::bail!("Source image stream produced 0 bytes — aborting flash");
    }

    on_progress(FlashProgress {
        phase: "Flushing hardware controller cache...",
        bytes_processed: total_written,
        total_bytes: total_written,
        speed_mbps: 0.0,
    });

    flush_fn(device)?;

    let expected_full_hash = sha256_hex(full_source_hasher);

    match verify_mode {
        VerifyMode::None => {}
        VerifyMode::Fast => {
            let verify_start = Instant::now();
            let total_samples = fast_samples.len().max(1) as u64;
            for (idx, (offset, sample_len, expected_digest)) in fast_samples.iter().enumerate() {
                device.seek(SeekFrom::Start(*offset))?;
                let n = read_chunk_with_retry(
                    device,
                    *offset,
                    &mut buf[..*sample_len],
                    cancel_flag,
                )?;
                if n != *sample_len {
                    anyhow::bail!("Unexpected EOF during Fast Verify at offset {}", offset);
                }
                let mut sh = Sha256::new();
                sh.update(&buf[..*sample_len]);
                let actual: [u8; 32] = sh.finalize().into();
                if &actual != expected_digest {
                    anyhow::bail!(
                        "Fast Verify SHA-256 mismatch on hardware sector at offset {}",
                        offset
                    );
                }
                let elapsed = verify_start.elapsed().as_secs_f64().max(0.001);
                let speed_mbps = (((idx + 1) * *sample_len) as f64 / (1024.0 * 1024.0)) / elapsed;
                on_progress(FlashProgress {
                    phase: "Phase 2/2: Fast-Verifying hardware sectors...",
                    bytes_processed: (idx as u64 + 1) * (total_written / total_samples),
                    total_bytes: total_written,
                    speed_mbps,
                });
            }
        }
        VerifyMode::Full => {
            let expected_tail_hash = sha256_hex(tail_source_hasher);
            let verify_start = Instant::now();
            let mut tail_verify_hasher = Sha256::new();
            let mut verified_bytes: u64 = if deferred_first_chunk.is_some() {
                device
                    .seek(SeekFrom::Start(CHUNK_SIZE as u64))
                    .context("Failed to seek to 4 MB offset for verification")?;
                CHUNK_SIZE as u64
            } else {
                device
                    .seek(SeekFrom::Start(0))
                    .context("Failed to seek to sector 0 for verification")?;
                0
            };

            while verified_bytes < total_written {
                let to_read = ((total_written - verified_bytes) as usize).min(CHUNK_SIZE);
                let aligned_read = (to_read + SECTOR_ALIGN - 1) & !(SECTOR_ALIGN - 1);

                let n = read_chunk_with_retry(
                    device,
                    verified_bytes,
                    &mut buf[..aligned_read],
                    cancel_flag,
                )?;
                if n < to_read {
                    anyhow::bail!(
                        "Unexpected EOF on raw device during verification (read {} of {} bytes)",
                        verified_bytes + (n as u64),
                        total_written
                    );
                }

                tail_verify_hasher.update(&buf[..to_read]);
                verified_bytes += to_read as u64;

                let elapsed = verify_start.elapsed().as_secs_f64().max(0.001);
                let speed_mbps = (verified_bytes as f64 / (1024.0 * 1024.0)) / elapsed;

                on_progress(FlashProgress {
                    phase: "Phase 2/2: Verifying 100% SHA-256 read-back...",
                    bytes_processed: verified_bytes,
                    total_bytes: total_written,
                    speed_mbps,
                });
            }

            let actual_tail_hash = sha256_hex(tail_verify_hasher);
            if actual_tail_hash != expected_tail_hash {
                anyhow::bail!(
                    "SHA-256 verification mismatch on data sectors! Expected: {}, Actual: {}",
                    expected_tail_hash,
                    actual_tail_hash
                );
            }
        }
    }

    if let Some(first_chunk) = deferred_first_chunk {
        device
            .seek(SeekFrom::Start(0))
            .context("Failed to seek to sector 0 for boot record commit")?;
        write_chunk_with_retry(device, 0, &first_chunk, cancel_flag)?;

        flush_fn(device)?;

        device
            .seek(SeekFrom::Start(0))
            .context("Failed to rewind to sector 0 for boot record verification")?;
        let n = read_chunk_with_retry(device, 0, &mut buf[..CHUNK_SIZE], cancel_flag)?;
        if n != CHUNK_SIZE || buf[..CHUNK_SIZE] != first_chunk[..] {
            anyhow::bail!("Boot record (sector 0) read-back verification mismatch!");
        }
    }

    Ok(expected_full_hash)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use std::fs::OpenOptions;

    fn temp_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("bootlite_test_{}_{}", std::process::id(), name))
    }

    #[test]
    fn test_normalize_sha256_input_and_validation() {
        let raw = "SHA256: E3B0C44298FC1C149AFBF4C8996FB92427AE41E4649B934CA495991B7852B855  ubuntu.iso";
        let norm = normalize_sha256_input(raw).unwrap();
        assert_eq!(
            norm,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert!(is_valid_sha256_hex(&norm));
        assert!(!is_valid_sha256_hex("not_hex"));
        assert!(!is_valid_sha256_hex("abcd"));
        assert_eq!(normalize_sha256_input("   "), None);
    }

    #[test]
    fn test_inspect_windows_udf_header() {
        let tmp = temp_path("win11.iso");
        let mut data = vec![0u8; 65536];
        data[0x8001..0x8006].copy_from_slice(b"CD001");
        data[0x8801..0x8806].copy_from_slice(b"NSR03");
        std::fs::write(&tmp, &data).unwrap();

        let meta = inspect_image(&tmp).unwrap();
        let _ = std::fs::remove_file(&tmp);
        assert!(meta.is_windows_udf_iso);
        assert!(meta.warning.is_none());
    }

    #[test]
    fn test_inspect_image_formats_and_no_false_windows_detection() {
        // 1. Plain El Torito ISO9660 (CD001 without MBR, UDF, or Microsoft PVD) must NOT be Windows
        let iso_plain = temp_path("plain_linux.iso");
        let mut data = vec![0u8; 65536];
        data[0x8001..0x8006].copy_from_slice(b"CD001");
        std::fs::write(&iso_plain, &data).unwrap();
        let meta = inspect_image(&iso_plain).unwrap();
        let _ = std::fs::remove_file(&iso_plain);
        assert!(!meta.is_windows_udf_iso);

        // 2. ISOHybrid (MBR + GPT + CD001)
        let iso_hybrid = temp_path("ubuntu.iso");
        let mut data = vec![0u8; 65536];
        data[510] = 0x55;
        data[511] = 0xAA;
        data[512..520].copy_from_slice(b"EFI PART");
        data[0x8001..0x8006].copy_from_slice(b"CD001");
        std::fs::write(&iso_hybrid, &data).unwrap();
        let meta = inspect_image(&iso_hybrid).unwrap();
        let _ = std::fs::remove_file(&iso_hybrid);
        assert!(!meta.is_windows_udf_iso);
        assert!(meta.scheme.contains("ISOHybrid"));
        assert!(meta.warning.is_none());

        // 3. Compressed Apple UDIF (.dmg) with koly trailer
        let dmg_path = temp_path("app.dmg");
        let mut dmg_data = vec![0u8; 4096];
        dmg_data[4096 - 512..4096 - 508].copy_from_slice(b"koly");
        std::fs::write(&dmg_path, &dmg_data).unwrap();
        let meta = inspect_image(&dmg_path).unwrap();
        let _ = std::fs::remove_file(&dmg_path);
        assert!(meta.scheme.contains("UDIF"));
        assert!(meta.warning.is_some());

        // 4. Compressed .img.gz with MBR signature
        let gz_path = temp_path("disk.img.gz");
        let mut raw = vec![0u8; 4096];
        raw[510] = 0x55;
        raw[511] = 0xAA;
        let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
        enc.write_all(&raw).unwrap();
        std::fs::write(&gz_path, enc.finish().unwrap()).unwrap();
        let meta = inspect_image(&gz_path).unwrap();
        let _ = std::fs::remove_file(&gz_path);
        assert!(meta.is_compressed);
        assert!(meta.scheme.contains("MBR"));

        // 5. Corrupt .xz reports warning instead of silently pretending raw
        let bad_xz = temp_path("corrupt.img.xz");
        std::fs::write(&bad_xz, b"not_a_valid_xz_stream_at_all").unwrap();
        let meta = inspect_image(&bad_xz).unwrap();
        let _ = std::fs::remove_file(&bad_xz);
        assert!(meta.warning.is_some());
    }

    #[test]
    fn test_flash_stream_multi_chunk_full_fast_and_none() {
        // 9.5 MB payload (2 full 4MB chunks + unaligned 1.5MB+123B tail)
        let payload_len = CHUNK_SIZE * 2 + 1_500_123;
        let mut payload = vec![0u8; payload_len];
        for (i, b) in payload.iter_mut().enumerate() {
            *b = ((i * 31 + 7) & 0xFF) as u8;
        }
        payload[510] = 0x55;
        payload[511] = 0xAA;

        let expected_hash = sha256_hex(Sha256::new_with_prefix(&payload));
        let drive_size = 16 * 1024 * 1024u64;

        for mode in [VerifyMode::Full, VerifyMode::Fast, VerifyMode::None] {
            let dev_path = temp_path(&format!("mock_dev_{:?}.bin", mode));
            let mut dev = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(&dev_path)
                .unwrap();
            dev.set_len(drive_size).unwrap();

            let mut cursor = Cursor::new(&payload);
            let pos = AtomicU64::new(0);
            let mut phases = Vec::new();
            let got_hash = flash_stream_to_device(
                &mut cursor,
                &mut dev,
                drive_size,
                payload_len as u64,
                false,
                &pos,
                mode,
                None,
                |f| f.sync_all().map_err(Into::into),
                &mut |p| phases.push(p.phase.to_string()),
            )
            .unwrap();

            assert_eq!(got_hash, expected_hash);

            // Read back exact payload bytes from mock device file and verify
            dev.seek(SeekFrom::Start(0)).unwrap();
            let mut written = vec![0u8; payload_len];
            dev.read_exact(&mut written).unwrap();
            assert_eq!(written, payload);

            let _ = std::fs::remove_file(&dev_path);
        }
    }

    #[test]
    fn test_flash_stream_small_unaligned_and_exact_4mb() {
        for size in [12345usize, CHUNK_SIZE] {
            let mut payload = vec![0xA5u8; size];
            payload[0] = 0xEB;
            payload[510] = 0x55;
            payload[511] = 0xAA;
            let expected_hash = sha256_hex(Sha256::new_with_prefix(&payload));

            let dev_path = temp_path(&format!("small_dev_{}.bin", size));
            let mut dev = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(&dev_path)
                .unwrap();
            dev.set_len(8 * 1024 * 1024).unwrap();

            let mut cursor = Cursor::new(&payload);
            let pos = AtomicU64::new(0);
            let got = flash_stream_to_device(
                &mut cursor,
                &mut dev,
                8 * 1024 * 1024,
                size as u64,
                false,
                &pos,
                VerifyMode::Full,
                None,
                |f| f.sync_all().map_err(Into::into),
                &mut |_| {},
            )
            .unwrap();
            assert_eq!(got, expected_hash);

            dev.seek(SeekFrom::Start(0)).unwrap();
            let mut readback = vec![0u8; size];
            dev.read_exact(&mut readback).unwrap();
            assert_eq!(readback, payload);

            let _ = std::fs::remove_file(&dev_path);
        }
    }

    #[test]
    fn test_flash_stream_detects_corruption_and_errors() {
        // 1. Corrupt sector during flush -> VerifyMode::Full must fail
        let payload = vec![0x5Au8; CHUNK_SIZE + 8192];
        let dev_path = temp_path("corrupt_dev.bin");
        let mut dev = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&dev_path)
            .unwrap();
        dev.set_len(8 * 1024 * 1024).unwrap();

        let mut cursor = Cursor::new(&payload);
        let pos = AtomicU64::new(0);
        let err = flash_stream_to_device(
            &mut cursor,
            &mut dev,
            8 * 1024 * 1024,
            payload.len() as u64,
            false,
            &pos,
            VerifyMode::Full,
            None,
            |f| {
                // Corrupt a byte past 4MB during flush before verify
                f.seek(SeekFrom::Start(CHUNK_SIZE as u64 + 100))?;
                f.write_all(&[0xFF])?;
                f.sync_all().map_err(Into::into)
            },
            &mut |_| {},
        )
        .unwrap_err();
        assert!(err.to_string().contains("mismatch"));
        let _ = std::fs::remove_file(&dev_path);

        // 2. Empty stream must fail
        let dev_path2 = temp_path("empty_stream_dev.bin");
        let mut dev2 = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&dev_path2)
            .unwrap();
        dev2.set_len(8 * 1024 * 1024).unwrap();
        let mut empty_cursor = Cursor::new(Vec::<u8>::new());
        let err2 = flash_stream_to_device(
            &mut empty_cursor,
            &mut dev2,
            8 * 1024 * 1024,
            1,
            true,
            &AtomicU64::new(0),
            VerifyMode::Fast,
            None,
            |_| Ok(()),
            &mut |_| {},
        )
        .unwrap_err();
        assert!(err2.to_string().contains("0 bytes"));
        let _ = std::fs::remove_file(&dev_path2);

        // 3. Cancellation check
        let cancel = AtomicBool::new(true);
        let mut dev3 = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&dev_path2)
            .unwrap();
        dev3.set_len(8 * 1024 * 1024).unwrap();
        let mut c3 = Cursor::new(&payload);
        let err3 = flash_stream_to_device(
            &mut c3,
            &mut dev3,
            8 * 1024 * 1024,
            payload.len() as u64,
            false,
            &AtomicU64::new(0),
            VerifyMode::Fast,
            Some(&cancel),
            |_| Ok(()),
            &mut |_| {},
        )
        .unwrap_err();
        assert!(err3.to_string().contains("cancelled"));
        let _ = std::fs::remove_file(&dev_path2);
    }

    #[test]
    fn test_multistream_gzip_and_multistream_xz_decompression() {
        // Multi-stream GZIP
        let part1 = b"BootLite-Stream-One-";
        let part2 = b"BootLite-Stream-Two!";
        let mut gz_bytes = Vec::new();
        {
            let mut e1 = GzEncoder::new(&mut gz_bytes, Compression::fast());
            e1.write_all(part1).unwrap();
            e1.finish().unwrap();
        }
        {
            let mut e2 = GzEncoder::new(&mut gz_bytes, Compression::fast());
            e2.write_all(part2).unwrap();
            e2.finish().unwrap();
        }
        let mut gz_reader =
            open_decompressed_stream(Cursor::new(gz_bytes), CompressionKind::Gzip).unwrap();
        let mut out_gz = Vec::new();
        gz_reader.read_to_end(&mut out_gz).unwrap();
        assert_eq!(out_gz, b"BootLite-Stream-One-BootLite-Stream-Two!");

        // Multi-stream XZ with 4-byte zero padding between streams
        let mut xz_bytes = Vec::new();
        lzma_rs::xz_compress(&mut Cursor::new(part1), &mut xz_bytes).unwrap();
        xz_bytes.extend_from_slice(&[0, 0, 0, 0]);
        lzma_rs::xz_compress(&mut Cursor::new(part2), &mut xz_bytes).unwrap();
        let mut xz_reader =
            open_decompressed_stream(Cursor::new(xz_bytes), CompressionKind::Xz).unwrap();
        let mut out_xz = Vec::new();
        xz_reader.read_to_end(&mut out_xz).unwrap();
        assert_eq!(out_xz, b"BootLite-Stream-One-BootLite-Stream-Two!");
    }

    #[test]
    fn test_compute_image_sha256() {
        let p = temp_path("sha256_check.bin");
        let data = b"bootlite sha256 verification payload";
        std::fs::write(&p, data).unwrap();
        let expected = sha256_hex(Sha256::new_with_prefix(data));
        let got = compute_image_sha256(&p, None, |_| {}).unwrap();
        let _ = std::fs::remove_file(&p);
        assert_eq!(got, expected);
    }
}
