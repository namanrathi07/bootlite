use crate::unattend::{generate_autopilot_cmd_launcher, generate_autopilot_ps1_script};
use crate::{FlashProgress, PartitionScheme, UsbDrive, VerifyMode};
use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const COPY_CHUNK: usize = 8 * 1024 * 1024;
const FAT32_MAX_FILE_SIZE: u64 = 4_000_000_000;
pub const WIN_ISO_OVERHEAD_BYTES: u64 = 700_000_000;

/// Fixed least-used drive letters on Windows so USB formatting never shifts letters across runs:
/// - `W:` is always preferred for the main Windows Setup partition (`WINSETUP`)
/// - `V:` is always preferred for the secondary FAT32 UEFI boot partition (`WINBOOT`)
pub const FIXED_WINSETUP_LETTER: char = 'W';
pub const FIXED_WINBOOT_LETTER: char = 'V';

/// Encodes a PowerShell script as UTF-16LE Base64 for `powershell.exe -EncodedCommand`.
pub fn encode_powershell_utf16le_base64(script: &str) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut bytes = Vec::with_capacity(script.len() * 2);
    for u in script.encode_utf16() {
        bytes.extend_from_slice(&u.to_le_bytes());
    }

    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;

        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Builds a synchronous Windows Storage Management PowerShell script (`Clear-Disk` -> `Initialize-Disk`
/// -> `New-Partition` -> `Format-Volume`) that pins the USB drive to fixed drive letters (`W:` and `V:`),
/// only falling back to an unused high letter (`U:`..`M:`) if `W:` or `V:` is already occupied on the host.
pub fn build_windows_storage_ps_script(
    disk_num: u32,
    scheme: PartitionScheme,
    needs_dual: bool,
    drive_size_bytes: u64,
) -> String {
    let style = if matches!(scheme, PartitionScheme::Gpt) {
        "GPT"
    } else {
        "MBR"
    };
    let active_arg = if style == "MBR" { " -IsActive" } else { "" };
    let max_fat32_arg = if drive_size_bytes > 32 * 1024 * 1024 * 1024 {
        "-Size 32000MB"
    } else {
        "-UseMaximumSize"
    };

    if needs_dual {
        format!(
            r#"
$ErrorActionPreference = 'Stop'
$used = @((Get-PSDrive -PSProvider FileSystem -ErrorAction SilentlyContinue).Name | ForEach-Object {{ [string]$_ }}) + @((Get-Volume | Where-Object {{ $_.DriveLetter }}).DriveLetter | ForEach-Object {{ [string]$_ }})
$efiLetter = '{FIXED_WINBOOT_LETTER}'
if ($used -contains $efiLetter) {{
    foreach ($c in @('U','T','S','R','Q','P','O','N','M')) {{
        if ($used -notcontains $c) {{ $efiLetter = $c; break }}
    }}
}}
$dataLetter = '{FIXED_WINSETUP_LETTER}'
if (($used -contains $dataLetter) -or ($dataLetter -eq $efiLetter)) {{
    foreach ($c in @('U','T','S','R','Q','P','O','N','M')) {{
        if (($used -notcontains $c) -and ($c -ne $efiLetter)) {{ $dataLetter = $c; break }}
    }}
}}
Set-Disk -Number {disk_num} -IsReadOnly $false -ErrorAction SilentlyContinue
try {{ Clear-Disk -Number {disk_num} -RemoveData -RemoveOEM -Confirm:$false -ErrorAction Stop }} catch {{}}
Initialize-Disk -Number {disk_num} -PartitionStyle {style} -ErrorAction SilentlyContinue
$p1 = New-Partition -DiskNumber {disk_num} -Size 1024MB -DriveLetter $efiLetter{active_arg}
Format-Volume -Partition $p1 -FileSystem FAT32 -NewFileSystemLabel 'WINBOOT' -Confirm:$false | Out-Null
$p2 = New-Partition -DiskNumber {disk_num} -UseMaximumSize -DriveLetter $dataLetter
Format-Volume -Partition $p2 -FileSystem NTFS -NewFileSystemLabel 'WINSETUP' -Confirm:$false | Out-Null
Write-Output "WINBOOT_ROOT:${{efiLetter}}:\"
Write-Output "WINSETUP_ROOT:${{dataLetter}}:\"
"#
        )
    } else {
        format!(
            r#"
$ErrorActionPreference = 'Stop'
$used = @((Get-PSDrive -PSProvider FileSystem -ErrorAction SilentlyContinue).Name | ForEach-Object {{ [string]$_ }}) + @((Get-Volume | Where-Object {{ $_.DriveLetter }}).DriveLetter | ForEach-Object {{ [string]$_ }})
$dataLetter = '{FIXED_WINSETUP_LETTER}'
if ($used -contains $dataLetter) {{
    foreach ($c in @('U','T','S','R','Q','P','O','N','M')) {{
        if ($used -notcontains $c) {{ $dataLetter = $c; break }}
    }}
}}
Set-Disk -Number {disk_num} -IsReadOnly $false -ErrorAction SilentlyContinue
try {{ Clear-Disk -Number {disk_num} -RemoveData -RemoveOEM -Confirm:$false -ErrorAction Stop }} catch {{}}
Initialize-Disk -Number {disk_num} -PartitionStyle {style} -ErrorAction SilentlyContinue
$p1 = New-Partition -DiskNumber {disk_num} {max_fat32_arg} -DriveLetter $dataLetter{active_arg}
Format-Volume -Partition $p1 -FileSystem FAT32 -NewFileSystemLabel 'WINSETUP' -Confirm:$false | Out-Null
Write-Output "WINSETUP_ROOT:${{dataLetter}}:\"
"#
        )
    }
}

fn with_fs_retry<T, F>(mut op: F) -> std::io::Result<T>
where
    F: FnMut() -> std::io::Result<T>,
{
    let mut attempt = 0;
    loop {
        match op() {
            Ok(val) => return Ok(val),
            Err(e) => {
                attempt += 1;
                if attempt >= 10 {
                    return Err(e);
                }
                std::thread::sleep(Duration::from_millis(350));
            }
        }
    }
}

fn collect_files(dir: &Path, out: &mut Vec<(PathBuf, u64)>) -> Result<()> {
    if !dir.is_dir() {
        return Ok(());
    }
    let entries = with_fs_retry(|| fs::read_dir(dir))
        .with_context(|| format!("Failed to read directory: {}", dir.display()))?;
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let meta = with_fs_retry(|| entry.metadata())?;
        if meta.is_dir() {
            collect_files(&path, out)?;
        } else if meta.is_file() {
            out.push((path, meta.len()));
        }
    }
    Ok(())
}

fn has_large_wim_file(iso_root: &Path) -> Result<bool> {
    let mut files = Vec::new();
    collect_files(iso_root, &mut files)?;
    Ok(files.iter().any(|(_, len)| *len >= FAT32_MAX_FILE_SIZE))
}

fn is_uefi_boot_file(rel_lower: &str) -> bool {
    rel_lower == "bootmgr"
        || rel_lower == "bootmgr.efi"
        || rel_lower.starts_with("boot/")
        || rel_lower.starts_with("efi/")
        || rel_lower == "sources/boot.wim"
}

#[allow(clippy::too_many_arguments)]
fn copy_and_hash_file<F>(
    src: &Path,
    dst: &Path,
    file_len: u64,
    cancel_flag: Option<&AtomicBool>,
    buf: &mut [u8],
    stream_hasher: &mut Sha256,
    bytes_done: &mut u64,
    total_bytes: u64,
    start_time: Instant,
    label: &str,
    on_progress: &mut F,
) -> Result<[u8; 32]>
where
    F: FnMut(FlashProgress),
{
    if let Some(parent) = dst.parent() {
        with_fs_retry(|| fs::create_dir_all(parent)).with_context(|| {
            format!(
                "Failed to create USB directory '{}' (verify USB connection)",
                parent.display()
            )
        })?;
    }
    let mut reader = with_fs_retry(|| File::open(src))
        .with_context(|| format!("Failed to open ISO source file: {}", src.display()))?;
    let mut writer = with_fs_retry(|| File::create(dst))
        .with_context(|| format!("Failed to create USB file: {}", dst.display()))?;

    let mut file_hasher = Sha256::new();
    loop {
        if let Some(flag) = cancel_flag {
            if flag.load(Ordering::Relaxed) {
                anyhow::bail!("Windows ISO build cancelled by user");
            }
        }
        let n = reader.read(buf)?;
        if n == 0 {
            break;
        }
        writer.write_all(&buf[..n])?;
        file_hasher.update(&buf[..n]);
        stream_hasher.update(&buf[..n]);
        *bytes_done += n as u64;

        let elapsed = start_time.elapsed().as_secs_f64().max(0.001);
        let speed_mbps = (*bytes_done as f64 / (1024.0 * 1024.0)) / elapsed;
        on_progress(FlashProgress {
            phase: label,
            bytes_processed: *bytes_done,
            total_bytes: total_bytes.max(*bytes_done),
            speed_mbps,
        });
    }

    if file_len >= 64 * 1024 * 1024 {
        let _ = writer.sync_all();
    }
    Ok(file_hasher.finalize().into())
}

#[allow(clippy::too_many_arguments)]
fn verify_usb_file_readback<F>(
    usb_file: &Path,
    expected_digest: &[u8; 32],
    cancel_flag: Option<&AtomicBool>,
    buf: &mut [u8],
    bytes_verified: &mut u64,
    total_verify_bytes: u64,
    start_time: Instant,
    on_progress: &mut F,
) -> Result<()>
where
    F: FnMut(FlashProgress),
{
    let mut reader = with_fs_retry(|| File::open(usb_file)).with_context(|| {
        format!(
            "Failed to open USB file for verification: {}",
            usb_file.display()
        )
    })?;
    let mut hasher = Sha256::new();

    loop {
        if let Some(flag) = cancel_flag {
            if flag.load(Ordering::Relaxed) {
                anyhow::bail!("Verification cancelled by user");
            }
        }
        let n = reader.read(buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        *bytes_verified += n as u64;

        let elapsed = start_time.elapsed().as_secs_f64().max(0.001);
        let speed_mbps = (*bytes_verified as f64 / (1024.0 * 1024.0)) / elapsed;
        on_progress(FlashProgress {
            phase: "Phase 2/2: Verifying written Windows USB files...",
            bytes_processed: *bytes_verified,
            total_bytes: total_verify_bytes.max(*bytes_verified),
            speed_mbps,
        });
    }

    let actual: [u8; 32] = hasher.finalize().into();
    if &actual != expected_digest {
        anyhow::bail!(
            "SHA-256 read-back verification failed for USB file: {}",
            usb_file.display()
        );
    }
    Ok(())
}

fn fast_verify_spot_check(
    src_file: &Path,
    usb_file: &Path,
    file_len: u64,
    cancel_flag: Option<&AtomicBool>,
) -> Result<()> {
    let meta = with_fs_retry(|| fs::metadata(usb_file)).with_context(|| {
        format!(
            "Missing written file on USB drive: {}",
            usb_file.display()
        )
    })?;
    if meta.len() != file_len {
        anyhow::bail!(
            "File size mismatch on USB for {} (expected {}, got {})",
            usb_file.display(),
            file_len,
            meta.len()
        );
    }
    if file_len == 0 {
        return Ok(());
    }

    let sample_size: usize = 512 * 1024;
    let mut src = with_fs_retry(|| File::open(src_file))?;
    let mut dst = with_fs_retry(|| File::open(usb_file))?;
    let mut b1 = vec![0u8; sample_size];
    let mut b2 = vec![0u8; sample_size];

    let offsets = if file_len <= (sample_size as u64) * 2 {
        vec![0u64]
    } else {
        vec![
            0u64,
            file_len / 2,
            file_len.saturating_sub(sample_size as u64),
        ]
    };

    for off in offsets {
        if let Some(flag) = cancel_flag {
            if flag.load(Ordering::Relaxed) {
                anyhow::bail!("Verification cancelled by user");
            }
        }
        src.seek(SeekFrom::Start(off))?;
        dst.seek(SeekFrom::Start(off))?;
        let to_read = ((file_len - off) as usize).min(sample_size);
        src.read_exact(&mut b1[..to_read])?;
        dst.read_exact(&mut b2[..to_read])?;
        if b1[..to_read] != b2[..to_read] {
            anyhow::bail!(
                "Spot-check verification mismatch in {} at offset {}",
                usb_file.display(),
                off
            );
        }
    }
    Ok(())
}

fn copy_and_verify_windows_tree<F>(
    iso_root: &Path,
    efi_mount: Option<&Path>,
    data_mount: &Path,
    verify_mode: VerifyMode,
    unattend_xml: Option<&str>,
    cancel_flag: Option<&AtomicBool>,
    on_progress: &mut F,
) -> Result<String>
where
    F: FnMut(FlashProgress),
{
    let mut all_files = Vec::new();
    collect_files(iso_root, &mut all_files)?;
    if all_files.is_empty() {
        anyhow::bail!("Mounted Windows ISO appears empty or unreadable");
    }

    let is_dual = efi_mount.is_some();
    let mut total_write_bytes: u64 = 0;
    for (p, len) in &all_files {
        let rel = p
            .strip_prefix(iso_root)
            .unwrap_or(p)
            .to_string_lossy()
            .replace('\\', "/")
            .to_ascii_lowercase();
        if is_dual {
            if is_uefi_boot_file(&rel) {
                total_write_bytes += *len;
            }
            if rel != "sources/boot.wim" {
                total_write_bytes += *len;
            }
        } else {
            total_write_bytes += *len;
        }
    }

    let mut buf = vec![0u8; COPY_CHUNK];
    let mut stream_hasher = Sha256::new();
    let mut written_targets: Vec<(PathBuf, PathBuf, u64, [u8; 32])> = Vec::new();
    let mut bytes_done: u64 = 0;
    let write_start = Instant::now();

    if let Some(efi_dir) = efi_mount {
        for (src_path, file_len) in &all_files {
            let rel_path = src_path.strip_prefix(iso_root).unwrap_or(src_path);
            let rel_lower = rel_path
                .to_string_lossy()
                .replace('\\', "/")
                .to_ascii_lowercase();

            if is_uefi_boot_file(&rel_lower) {
                let dst_efi = efi_dir.join(rel_path);
                let digest = copy_and_hash_file(
                    src_path,
                    &dst_efi,
                    *file_len,
                    cancel_flag,
                    &mut buf,
                    &mut stream_hasher,
                    &mut bytes_done,
                    total_write_bytes,
                    write_start,
                    "Phase 1/2: Writing UEFI FAT32 Bootloader (WINBOOT)...",
                    on_progress,
                )?;
                written_targets.push((src_path.clone(), dst_efi, *file_len, digest));
            }
        }
    }

    for (src_path, file_len) in &all_files {
        let rel_path = src_path.strip_prefix(iso_root).unwrap_or(src_path);
        let rel_lower = rel_path
            .to_string_lossy()
            .replace('\\', "/")
            .to_ascii_lowercase();

        if is_dual && rel_lower == "sources/boot.wim" {
            continue;
        }

        let dst_data = data_mount.join(rel_path);
        let digest = copy_and_hash_file(
            src_path,
            &dst_data,
            *file_len,
            cancel_flag,
            &mut buf,
            &mut stream_hasher,
            &mut bytes_done,
            total_write_bytes,
            write_start,
            "Phase 1/2: Streaming Windows Setup & install.wim (WINSETUP)...",
            on_progress,
        )?;
        written_targets.push((src_path.clone(), dst_data, *file_len, digest));
    }

    // Provision \AutoPilot\ folder and scripts strictly on the USB drive
    for root_dir in [efi_mount, Some(data_mount)].into_iter().flatten() {
        let ap_dir = root_dir.join("AutoPilot");
        let _ = with_fs_retry(|| fs::create_dir_all(&ap_dir));
        let _ = with_fs_retry(|| {
            fs::write(
                ap_dir.join("Extract-AutoPilotHash.ps1"),
                generate_autopilot_ps1_script().as_bytes(),
            )
        });
        let _ = with_fs_retry(|| {
            fs::write(
                ap_dir.join("Extract-AutoPilotHash.cmd"),
                generate_autopilot_cmd_launcher().as_bytes(),
            )
        });
    }

    // Write autounattend.xml strictly to the USB root
    if let Some(xml) = unattend_xml {
        if let Some(efi_dir) = efi_mount {
            with_fs_retry(|| fs::write(efi_dir.join("autounattend.xml"), xml.as_bytes()))
                .context("Failed to write autounattend.xml to WINBOOT partition")?;
        }
        with_fs_retry(|| fs::write(data_mount.join("autounattend.xml"), xml.as_bytes()))
            .context("Failed to write autounattend.xml to WINSETUP partition")?;
    }

    match verify_mode {
        VerifyMode::None => {}
        VerifyMode::Fast => {
            on_progress(FlashProgress {
                phase: "Phase 2/2: Fast-Verifying Windows Bootloaders & WIM integrity...",
                bytes_processed: total_write_bytes,
                total_bytes: total_write_bytes,
                speed_mbps: 0.0,
            });
            for (src_path, usb_path, file_len, _) in &written_targets {
                let rel_lower = src_path
                    .strip_prefix(iso_root)
                    .unwrap_or(src_path)
                    .to_string_lossy()
                    .replace('\\', "/")
                    .to_ascii_lowercase();
                if *file_len >= 16 * 1024 * 1024
                    || rel_lower.ends_with(".efi")
                    || rel_lower == "bootmgr"
                    || rel_lower == "setup.exe"
                    || rel_lower == "boot/bcd"
                    || rel_lower == "efi/microsoft/boot/bcd"
                {
                    fast_verify_spot_check(src_path, usb_path, *file_len, cancel_flag)?;
                }
            }
        }
        VerifyMode::Full => {
            let mut bytes_verified: u64 = 0;
            let verify_start = Instant::now();
            for (_, usb_path, _, expected_digest) in &written_targets {
                verify_usb_file_readback(
                    usb_path,
                    expected_digest,
                    cancel_flag,
                    &mut buf,
                    &mut bytes_verified,
                    total_write_bytes,
                    verify_start,
                    on_progress,
                )?;
            }
        }
    }

    Ok(format!("{:x}", stream_hasher.finalize()))
}

#[cfg(target_os = "macos")]
fn get_macos_slice_mountpoint(slice_dev: &str) -> Option<PathBuf> {
    for attempt in 0..30 {
        if attempt == 10 {
            let _ = Command::new("diskutil").args(["mount", slice_dev]).status();
        }
        if let Ok(out) = Command::new("diskutil").args(["info", slice_dev]).output() {
            let text = String::from_utf8_lossy(&out.stdout);
            for line in text.lines() {
                if let Some(val) = line.trim().strip_prefix("Mount Point:") {
                    let mp = val.trim();
                    if !mp.is_empty() && mp.starts_with('/') {
                        let p = PathBuf::from(mp);
                        if p.is_dir() {
                            return Some(p);
                        }
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    None
}

#[cfg(target_os = "macos")]
pub fn flash_windows_iso_to_usb<F>(
    image_path: &Path,
    drive: &UsbDrive,
    scheme: PartitionScheme,
    verify_mode: VerifyMode,
    unattend_xml: Option<&str>,
    cancel_flag: Option<&AtomicBool>,
    mut on_progress: F,
) -> Result<String>
where
    F: FnMut(FlashProgress),
{
    if drive.bus.eq_ignore_ascii_case("Apple Fabric") || drive.is_system {
        anyhow::bail!("Safety lock: Refusing to format internal system disk");
    }

    let iso_size = crate::image_file_size(image_path)?;
    if drive.size_bytes < iso_size + WIN_ISO_OVERHEAD_BYTES {
        anyhow::bail!(
            "Target USB drive ({} bytes) is too small for Windows Setup ISO ({} bytes + 700 MB boot overhead)",
            drive.size_bytes,
            iso_size
        );
    }

    on_progress(FlashProgress {
        phase: "Windows ISO: Mounting UDF optical image...",
        bytes_processed: 0,
        total_bytes: 100,
        speed_mbps: 0.0,
    });

    let attach_out = Command::new("hdiutil")
        .args([
            "attach",
            "-readonly",
            "-nobrowse",
            "-noverify",
            &image_path.to_string_lossy(),
        ])
        .output()
        .context("Failed to execute hdiutil attach on Windows ISO")?;

    if !attach_out.status.success() {
        anyhow::bail!(
            "hdiutil failed to mount Windows ISO: {}",
            String::from_utf8_lossy(&attach_out.stderr).trim()
        );
    }

    let stdout = String::from_utf8_lossy(&attach_out.stdout);
    let mut iso_mount_opt = None;
    let mut attached_dev = None;
    for line in stdout.lines() {
        if let Some(dev) = line.split_whitespace().next() {
            if dev.starts_with("/dev/disk") && attached_dev.is_none() {
                attached_dev = Some(dev.to_string());
            }
        }
        if let Some(idx) = line.find("/Volumes/") {
            iso_mount_opt = Some(PathBuf::from(line[idx..].trim()));
        } else if let Some(idx) = line.find("/private/tmp/") {
            iso_mount_opt = Some(PathBuf::from(line[idx..].trim()));
        }
    }

    let iso_mount = iso_mount_opt
        .ok_or_else(|| anyhow::anyhow!("Could not locate mounted volume path from hdiutil"))?;

    struct IsoUnmountGuard(Option<String>);
    impl Drop for IsoUnmountGuard {
        fn drop(&mut self) {
            if let Some(dev) = &self.0 {
                let _ = Command::new("hdiutil")
                    .args(["detach", "-force", dev])
                    .status();
            }
        }
    }
    let _iso_guard = IsoUnmountGuard(attached_dev);

    let needs_dual = has_large_wim_file(&iso_mount)?;
    let disk_node = format!("/dev/{}", drive.id);
    let _ = crate::platform::unmount_drive(drive);
    let map_format = match scheme {
        PartitionScheme::Gpt => "GPTFormat",
        PartitionScheme::Auto | PartitionScheme::Mbr => "MBRFormat",
    };

    let stream_hash = if needs_dual {
        on_progress(FlashProgress {
            phase: "Windows ISO: Formatting USB (FAT32 UEFI + ExFAT Setup)...",
            bytes_processed: 5,
            total_bytes: 100,
            speed_mbps: 0.0,
        });

        let part_status = Command::new("diskutil")
            .args([
                "partitionDisk",
                &disk_node,
                map_format,
                "MS-DOS",
                "WINBOOT",
                "1024M",
                "ExFAT",
                "WINSETUP",
                "R",
            ])
            .status()
            .context("Failed to partition USB drive for Windows Setup")?;

        if !part_status.success() {
            anyhow::bail!("diskutil partitionDisk failed while creating Windows UEFI layout");
        }

        let s1 = format!("/dev/{}s1", drive.id);
        let s2 = format!("/dev/{}s2", drive.id);
        let efi_mount = get_macos_slice_mountpoint(&s1)
            .ok_or_else(|| anyhow::anyhow!("Failed to locate mount point for {}", s1))?;
        let data_mount = get_macos_slice_mountpoint(&s2)
            .ok_or_else(|| anyhow::anyhow!("Failed to locate mount point for {}", s2))?;

        copy_and_verify_windows_tree(
            &iso_mount,
            Some(&efi_mount),
            &data_mount,
            verify_mode,
            unattend_xml,
            cancel_flag,
            &mut on_progress,
        )?
    } else {
        on_progress(FlashProgress {
            phase: "Windows ISO: Formatting USB as Single FAT32 (WINSETUP)...",
            bytes_processed: 5,
            total_bytes: 100,
            speed_mbps: 0.0,
        });

        let part_status = Command::new("diskutil")
            .args(["eraseDisk", "MS-DOS", "WINSETUP", map_format, &disk_node])
            .status()
            .context("Failed to format USB drive as FAT32")?;

        if !part_status.success() {
            anyhow::bail!("diskutil eraseDisk failed while creating FAT32 layout");
        }

        let s1 = format!("/dev/{}s1", drive.id);
        let data_mount = get_macos_slice_mountpoint(&s1)
            .ok_or_else(|| anyhow::anyhow!("Failed to locate mount point for {}", s1))?;

        copy_and_verify_windows_tree(
            &iso_mount,
            None,
            &data_mount,
            verify_mode,
            unattend_xml,
            cancel_flag,
            &mut on_progress,
        )?
    };

    let _ = Command::new("sync").status();
    let _ = Command::new("diskutil")
        .args(["unmountDisk", &disk_node])
        .status();

    Ok(stream_hash)
}

#[cfg(target_os = "windows")]
fn run_powershell_encoded(script: &str) -> Result<String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x08000000;

    let encoded = encode_powershell_utf16le_base64(script);
    let out = Command::new("powershell")
        .creation_flags(CREATE_NO_WINDOW)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-EncodedCommand",
            &encoded,
        ])
        .output()
        .context("Failed to execute Windows PowerShell")?;

    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if !out.status.success() {
        let clean_err: String = stderr
            .lines()
            .map(|l| l.trim())
            .filter(|l| !l.is_empty() && !l.starts_with("+") && !l.starts_with("At line:"))
            .collect::<Vec<&str>>()
            .join(" ");
        anyhow::bail!(
            "{}",
            if !clean_err.is_empty() {
                clean_err
            } else if !stdout.is_empty() {
                stdout
            } else {
                "PowerShell Storage operation returned non-zero exit code".to_string()
            }
        );
    }
    Ok(stdout)
}

#[cfg(target_os = "windows")]
pub fn flash_windows_iso_to_usb<F>(
    image_path: &Path,
    drive: &UsbDrive,
    scheme: PartitionScheme,
    verify_mode: VerifyMode,
    unattend_xml: Option<&str>,
    cancel_flag: Option<&AtomicBool>,
    mut on_progress: F,
) -> Result<String>
where
    F: FnMut(FlashProgress),
{
    let Some(disk_num) = drive
        .id
        .strip_prefix("PhysicalDrive")
        .and_then(|s| s.parse::<u32>().ok())
    else {
        anyhow::bail!("Invalid Windows PhysicalDrive ID: {}", drive.id);
    };
    if disk_num == 0 || drive.is_system {
        anyhow::bail!("Safety lock: Refusing to format PhysicalDrive0");
    }

    let iso_size = fs::metadata(image_path)?.len();
    if drive.size_bytes < iso_size + WIN_ISO_OVERHEAD_BYTES {
        anyhow::bail!(
            "Target USB drive ({} bytes) is too small for Windows Setup ISO ({} bytes + 700 MB boot overhead)",
            drive.size_bytes,
            iso_size
        );
    }

    // 1. Release existing drive letters & wipe stale partition layout at kernel level first
    let _ = crate::platform::unmount_drive(drive);
    crate::platform::finish_device(None);

    on_progress(FlashProgress {
        phase: "Windows ISO: Mounting source ISO & waiting for UDF filesystem...",
        bytes_processed: 0,
        total_bytes: 100,
        speed_mbps: 0.0,
    });

    let clean_iso_path = image_path
        .canonicalize()
        .unwrap_or_else(|_| image_path.to_path_buf());
    let iso_str = clean_iso_path
        .to_string_lossy()
        .strip_prefix(r"\\?\")
        .unwrap_or(&clean_iso_path.to_string_lossy())
        .replace('\'', "''");

    let mount_ps = format!(
        r#"
$ErrorActionPreference = 'Stop'
$isoPath = '{iso_str}'
$img = Get-DiskImage -ImagePath $isoPath -ErrorAction SilentlyContinue
if (-not $img -or -not $img.Attached) {{
    $img = Mount-DiskImage -ImagePath $isoPath -PassThru -ErrorAction Stop
}}
for ($i = 0; $i -lt 30; $i++) {{
    $vol = Get-DiskImage -ImagePath $isoPath -ErrorAction SilentlyContinue | Get-Volume -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($vol) {{
        $dl = [char]$vol.DriveLetter
        if ([char]::IsLetter($dl)) {{
            $root = "{{0}}:\" -f $dl
            if (Test-Path -LiteralPath $root) {{
                Write-Output "ISO_MOUNT:$root"
                exit 0
            }}
        }}
    }}
    Start-Sleep -Milliseconds 300
}}
throw "Windows mounted the ISO image, but no drive letter was assigned to the virtual DVD drive."
"#
    );

    let mount_out = run_powershell_encoded(&mount_ps)
        .context("Failed to mount Windows ISO image via Mount-DiskImage")?;

    let iso_root = mount_out
        .lines()
        .find_map(|l| l.trim().strip_prefix("ISO_MOUNT:"))
        .map(|s| PathBuf::from(s.trim()))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "Could not determine mounted Windows ISO drive letter (output: {})",
                mount_out
            )
        })?;

    struct WinIsoGuard(String);
    impl Drop for WinIsoGuard {
        fn drop(&mut self) {
            let dismount_ps = format!(
                "Dismount-DiskImage -ImagePath '{}' -ErrorAction SilentlyContinue",
                self.0
            );
            let _ = run_powershell_encoded(&dismount_ps);
        }
    }
    let _guard = WinIsoGuard(iso_str);

    let needs_dual = has_large_wim_file(&iso_root)?;

    on_progress(FlashProgress {
        phase: if needs_dual {
            "Windows ISO: Partitioning & formatting USB (V:\\ WINBOOT + W:\\ WINSETUP)..."
        } else {
            "Windows ISO: Formatting USB as FAT32 (W:\\ WINSETUP)..."
        },
        bytes_processed: 4,
        total_bytes: 100,
        speed_mbps: 0.0,
    });

    // 2. Synchronous Windows Storage Management formatting (sticks to fixed W: and V: letters)
    let storage_ps = build_windows_storage_ps_script(disk_num, scheme, needs_dual, drive.size_bytes);
    let storage_out = run_powershell_encoded(&storage_ps)
        .with_context(|| format!("Failed to partition and format USB Disk {}", disk_num))?;

    let efi_mount_opt = storage_out
        .lines()
        .find_map(|l| l.trim().strip_prefix("WINBOOT_ROOT:"))
        .map(|s| PathBuf::from(s.trim()));

    let data_mount = storage_out
        .lines()
        .find_map(|l| l.trim().strip_prefix("WINSETUP_ROOT:"))
        .map(|s| PathBuf::from(s.trim()))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "USB partition WINSETUP did not report a drive letter after formatting (output: {})",
                storage_out
            )
        })?;

    if !data_mount.is_dir() {
        anyhow::bail!(
            "USB drive root '{}' is not accessible after formatting",
            data_mount.display()
        );
    }

    let stream_hash = if needs_dual {
        let efi_mount = efi_mount_opt.ok_or_else(|| {
            anyhow::anyhow!("USB partition WINBOOT did not report a drive letter after formatting")
        })?;
        if !efi_mount.is_dir() {
            anyhow::bail!(
                "USB boot partition '{}' is not accessible after formatting",
                efi_mount.display()
            );
        }
        copy_and_verify_windows_tree(
            &iso_root,
            Some(&efi_mount),
            &data_mount,
            verify_mode,
            unattend_xml,
            cancel_flag,
            &mut on_progress,
        )?
    } else {
        copy_and_verify_windows_tree(
            &iso_root,
            None,
            &data_mount,
            verify_mode,
            unattend_xml,
            cancel_flag,
            &mut on_progress,
        )?
    };

    Ok(stream_hash)
}

#[cfg(target_os = "linux")]
pub fn flash_windows_iso_to_usb<F>(
    image_path: &Path,
    drive: &UsbDrive,
    scheme: PartitionScheme,
    verify_mode: VerifyMode,
    unattend_xml: Option<&str>,
    cancel_flag: Option<&AtomicBool>,
    mut on_progress: F,
) -> Result<String>
where
    F: FnMut(FlashProgress),
{
    if drive.is_system {
        anyhow::bail!("Safety lock: Refusing to format system disk");
    }

    let iso_size = fs::metadata(image_path)?.len();
    if drive.size_bytes < iso_size + WIN_ISO_OVERHEAD_BYTES {
        anyhow::bail!(
            "Target USB drive ({} bytes) is too small for Windows Setup ISO ({} bytes + 700 MB boot overhead)",
            drive.size_bytes,
            iso_size
        );
    }

    crate::platform::unmount_drive(drive)?;

    let pid = std::process::id();
    let iso_mnt = PathBuf::from(format!("/tmp/bootlite_iso_{}", pid));
    let efi_mnt = PathBuf::from(format!("/tmp/bootlite_efi_{}", pid));
    let data_mnt = PathBuf::from(format!("/tmp/bootlite_data_{}", pid));
    let _ = fs::create_dir_all(&iso_mnt);
    let _ = fs::create_dir_all(&efi_mnt);
    let _ = fs::create_dir_all(&data_mnt);

    struct LinuxMountGuard(Vec<PathBuf>);
    impl Drop for LinuxMountGuard {
        fn drop(&mut self) {
            let _ = Command::new("sync").status();
            for m in &self.0 {
                let _ = Command::new("umount").arg(m).status();
                let _ = fs::remove_dir_all(m);
            }
        }
    }
    let _guard = LinuxMountGuard(vec![iso_mnt.clone(), efi_mnt.clone(), data_mnt.clone()]);

    let m1 = Command::new("mount")
        .args([
            "-o",
            "loop,ro",
            &image_path.to_string_lossy(),
            &iso_mnt.to_string_lossy(),
        ])
        .status()
        .context("Failed to loop-mount Windows ISO on Linux")?;
    if !m1.success() {
        anyhow::bail!("Failed to mount Windows ISO image via loop device");
    }

    let needs_dual = has_large_wim_file(&iso_mnt)?;
    let dev = format!("/dev/{}", drive.id);
    let use_gpt = matches!(scheme, PartitionScheme::Gpt);
    let label_type = if use_gpt { "gpt" } else { "msdos" };
    let boot_flag = if use_gpt { "esp" } else { "boot" };

    on_progress(FlashProgress {
        phase: "Windows ISO: Partitioning USB (FAT32 EFI + NTFS/ExFAT)...",
        bytes_processed: 0,
        total_bytes: 100,
        speed_mbps: 0.0,
    });

    let stream_hash = if needs_dual {
        let status = Command::new("parted")
            .args([
                "-s",
                &dev,
                "mklabel",
                label_type,
                "mkpart",
                "primary",
                "fat32",
                "1MiB",
                "1025MiB",
                "set",
                "1",
                boot_flag,
                "on",
                "mkpart",
                "primary",
                "ntfs",
                "1025MiB",
                "100%",
            ])
            .status()
            .context("Failed to run parted for Windows USB layout")?;

        if !status.success() {
            anyhow::bail!("parted failed while creating partition layout on {}", dev);
        }

        let _ = Command::new("partprobe").arg(&dev).status();
        std::thread::sleep(Duration::from_millis(800));

        let (p1, p2) = if drive.id.starts_with("mmcblk") || drive.id.starts_with("loop") {
            (
                format!("/dev/{}p1", drive.id),
                format!("/dev/{}p2", drive.id),
            )
        } else {
            (format!("/dev/{}1", drive.id), format!("/dev/{}2", drive.id))
        };

        let vfat_ok = Command::new("mkfs.vfat")
            .args(["-F", "32", "-n", "WINBOOT", &p1])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !vfat_ok {
            anyhow::bail!(
                "Failed to format {} as FAT32 — please install dosfstools",
                p1
            );
        }

        let ntfs_ok = Command::new("mkfs.ntfs")
            .args(["-Q", "-L", "WINSETUP", &p2])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ntfs_ok {
            let exfat_ok = Command::new("mkfs.exfat")
                .args(["-n", "WINSETUP", &p2])
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if !exfat_ok {
                anyhow::bail!(
                    "Failed to format {} — please install ntfs-3g or exfatprogs",
                    p2
                );
            }
        }

        let m2 = Command::new("mount")
            .args([p1.as_str(), &efi_mnt.to_string_lossy()])
            .status()?;
        let m3 = Command::new("mount")
            .args([p2.as_str(), &data_mnt.to_string_lossy()])
            .status()?;

        if !m2.success() || !m3.success() {
            anyhow::bail!("Failed to mount target USB partitions on Linux");
        }

        copy_and_verify_windows_tree(
            &iso_mnt,
            Some(&efi_mnt),
            &data_mnt,
            verify_mode,
            unattend_xml,
            cancel_flag,
            &mut on_progress,
        )?
    } else {
        let status = Command::new("parted")
            .args([
                "-s",
                &dev,
                "mklabel",
                label_type,
                "mkpart",
                "primary",
                "fat32",
                "1MiB",
                "100%",
                "set",
                "1",
                boot_flag,
                "on",
            ])
            .status()
            .context("Failed to run parted for FAT32 Windows USB layout")?;

        if !status.success() {
            anyhow::bail!("parted failed while creating FAT32 layout on {}", dev);
        }

        let _ = Command::new("partprobe").arg(&dev).status();
        std::thread::sleep(Duration::from_millis(800));

        let p1 = if drive.id.starts_with("mmcblk") || drive.id.starts_with("loop") {
            format!("/dev/{}p1", drive.id)
        } else {
            format!("/dev/{}1", drive.id)
        };

        let vfat_ok = Command::new("mkfs.vfat")
            .args(["-F", "32", "-n", "WINSETUP", &p1])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !vfat_ok {
            anyhow::bail!(
                "Failed to format {} as FAT32 — please install dosfstools",
                p1
            );
        }

        let m3 = Command::new("mount")
            .args([p1.as_str(), &data_mnt.to_string_lossy()])
            .status()?;
        if !m3.success() {
            anyhow::bail!("Failed to mount FAT32 USB partition on Linux");
        }

        copy_and_verify_windows_tree(
            &iso_mnt,
            None,
            &data_mnt,
            verify_mode,
            unattend_xml,
            cancel_flag,
            &mut on_progress,
        )?
    };

    Ok(stream_hash)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_windows_storage_ps_script_uses_fixed_w_and_v_letters() {
        let dual_ps = build_windows_storage_ps_script(
            2,
            PartitionScheme::Auto,
            true,
            32 * 1024 * 1024 * 1024,
        );
        assert!(dual_ps.contains("$efiLetter = 'V'"));
        assert!(dual_ps.contains("$dataLetter = 'W'"));
        assert!(dual_ps.contains("Clear-Disk -Number 2"));
        assert!(dual_ps.contains("NewFileSystemLabel 'WINBOOT'"));
        assert!(dual_ps.contains("NewFileSystemLabel 'WINSETUP'"));
        assert!(dual_ps.contains("-IsActive"));
        assert!(dual_ps.contains("Get-PSDrive"));
    }

    #[test]
    fn test_windows_storage_ps_script_gpt_omits_isactive_and_caps_fat32() {
        let gpt_single = build_windows_storage_ps_script(
            3,
            PartitionScheme::Gpt,
            false,
            64 * 1024 * 1024 * 1024,
        );
        assert!(gpt_single.contains("-PartitionStyle GPT"));
        assert!(!gpt_single.contains("-IsActive"));
        assert!(gpt_single.contains("-Size 32000MB"));
    }

    #[test]
    fn test_encode_powershell_utf16le_base64() {
        // "hi" in UTF-16LE is 0x68 0x00 0x69 0x00 -> base64 "aABpAA=="
        assert_eq!(encode_powershell_utf16le_base64("hi"), "aABpAA==");
    }

    #[test]
    fn test_copy_and_verify_windows_tree_dual_and_single() {
        let base = std::env::temp_dir().join(format!(
            "bootlite_win_tree_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let iso_root = base.join("iso");
        let efi_dir = base.join("efi");
        let data_dir = base.join("data");
        fs::create_dir_all(iso_root.join("efi/boot")).unwrap();
        fs::create_dir_all(iso_root.join("sources")).unwrap();
        fs::create_dir_all(&efi_dir).unwrap();
        fs::create_dir_all(&data_dir).unwrap();

        fs::write(iso_root.join("bootmgr"), b"BOOTMGR").unwrap();
        fs::write(iso_root.join("efi/boot/bootx64.efi"), b"EFI_STUB").unwrap();
        fs::write(iso_root.join("sources/boot.wim"), b"BOOTWIM_DATA").unwrap();
        fs::write(iso_root.join("sources/install.wim"), b"INSTALLWIM_DATA").unwrap();

        let xml = "<unattend/>";
        let mut phases = Vec::new();
        let hash = copy_and_verify_windows_tree(
            &iso_root,
            Some(&efi_dir),
            &data_dir,
            VerifyMode::Full,
            Some(xml),
            None,
            &mut |p| phases.push(p.phase.to_string()),
        )
        .unwrap();
        assert_eq!(hash.len(), 64);

        // Dual partition layout assertions
        assert!(efi_dir.join("efi/boot/bootx64.efi").is_file());
        assert!(efi_dir.join("sources/boot.wim").is_file());
        assert!(!data_dir.join("sources/boot.wim").exists());
        assert!(data_dir.join("sources/install.wim").is_file());
        assert_eq!(
            fs::read_to_string(efi_dir.join("autounattend.xml")).unwrap(),
            xml
        );
        assert_eq!(
            fs::read_to_string(data_dir.join("autounattend.xml")).unwrap(),
            xml
        );
        assert!(efi_dir.join("AutoPilot/Extract-AutoPilotHash.ps1").is_file());
        assert!(data_dir.join("AutoPilot/Extract-AutoPilotHash.cmd").is_file());

        // Fast verify should pass on matching tree
        let fast_hash = copy_and_verify_windows_tree(
            &iso_root,
            None,
            &data_dir,
            VerifyMode::Fast,
            None,
            None,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(fast_hash.len(), 64);

        // Tamper detection check
        fs::write(data_dir.join("bootmgr"), b"TAMPER!").unwrap();
        let err = fast_verify_spot_check(
            &iso_root.join("bootmgr"),
            &data_dir.join("bootmgr"),
            7,
            None,
        )
        .unwrap_err();
        assert!(err.to_string().contains("mismatch"));

        let _ = fs::remove_dir_all(&base);
    }
}
