# Changelog

All notable changes to **BootLite** are documented in this file.

## [v0.7.0] - Major Dependency Upgrades (`eframe 0.38`, `wgpu 30`, `rfd 0.18`, `sha2 0.11`, `ruzstd 0.9`, `indicatif 0.18`) & CI Cleanup
### Changed
- **Upgraded Core & GUI Dependencies:** Upgraded `eframe`/`egui` (`0.29` -> `0.38` with `wgpu 30` DX12/Metal/Vulkan default and `glow 0.17` fallback), `rfd` (`0.15` -> `0.18`), `indicatif` (`0.17` -> `0.18`), `ruzstd` (`0.7` -> `0.9`), `sha2` (`0.10` -> `0.11`), and updated all transitive crates (`Cargo.lock`).
- **GitHub Actions CI/Release Cleanup:** Removed deprecated Node 20 `softprops/action-gh-release@v2` from `build.yml`, added `cargo test --workspace` to `build.yml`, and switched `release.yml` macOS runner to `macos-latest` (Apple Silicon).

## [v0.6.9] - Windows DirectX 12 (`wgpu`) & Multi-Backend Startup Fallback
### Fixed
- **Windows Startup & Graphics Compatibility:** Added DirectX 12 (`wgpu`) as the primary Windows renderer with automatic fallback to hardware OpenGL (`glow`) and software OpenGL (`glow` without hardware acceleration) so `BootLite-Windows-x86_64-Portable.exe` launches reliably on native GPUs, VMs, RDP, Windows Sandbox, and ARM64 Prism emulation.
- **Visible Fatal Error & Panic Dialogs on Windows:** Added native Win32 `MessageBoxW` reporting for startup failures and panics instead of silently exiting under `windows_subsystem = "windows"`.

## [v0.6.8] - Production Reliability, Multi-Stream XZ, Mac/Windows/Linux Fixes & Full Test Suite
### Fixed
- **macOS Raw Device Cache Flush (`ENOTTY` / `os error 25`):** Gracefully handle raw character devices (`/dev/rdiskN`) that return `ENOTTY` / `EINVAL` / `ENOTSUP` on `fsync()` / `F_NOCACHE` while keeping hardware error propagation intact.
- **Multi-Stream `.xz` Decompression:** Properly continue across concatenated `.xz` streams and zero-padding when `lzma-rs` signals end-of-stream with trailing data.
- **Expected SHA-256 Verification:** Verify compressed images (`.xz`, `.gz`, `.bz2`, `.zst`) against either the source file digest or decompressed stream digest, and fail fast on Windows ISO SHA-256 mismatches before formatting the USB drive.
- **ISO Inspection & TCC Safety:** Prevent plain El Torito ISO9660 images from being misclassified as Windows UDF ISOs, surface corrupt compressed headers, and use TCC-safe UID fallback for image metadata on macOS.
- **Windows / Linux / macOS Platform Fixes:** Omit `-IsActive` on GPT `New-Partition` calls, include `Get-PSDrive` in Windows drive-letter collision checks, honor `GPT` scheme and `1024M` `WINBOOT` on macOS Windows ISO builds, check `mkfs.vfat`/`parted` exit statuses on Linux, and fix Linux block-device prefix matching.
- **GUI Responsiveness & Accuracy:** Move 2.5s hotplug polling off the UI thread, cache source-on-target checks, gate Windows Studio logs on Windows ISOs, escape macOS `osascript` arguments, and sync AutoPilot UI descriptions.

## [v0.6.7] - Responsive Multi-OS UI & Windows AutoPilot Hardware Hash Extractor
### Added
- **Windows AutoPilot Hardware Hash Extractor (`\AutoPilot\`):** Automatically provisions `\AutoPilot\Extract-AutoPilotHash.ps1` and `\AutoPilot\Extract-AutoPilotHash.cmd` onto Windows Bootable USB drives. Extracts the laptop's 4K Hardware Hash (`MDM_DevDetail_Ext01`), Serial Number, and Product ID offline and writes Intune-ready CSV files (`AutoPilotHWID_<Serial>_<Host>.csv` and `AutoPilotHWID_Fleet.csv`) directly into the `AutoPilot` folder on the USB drive.
- **Responsive Multi-OS UI Layout:** Unlocked resizable viewport with minimum size constraints and refactored Step 1, Step 2, and Step 3 cards into non-overlapping wrapped multi-row layouts across macOS, Windows, and Linux.
- **Automated Unit Test Suite:** Added unit tests for `autounattend.xml` generation, AutoPilot script & CSV header generation, SHA-256 normalization, and bootable image header inspection.
