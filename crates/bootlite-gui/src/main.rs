#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use bootlite_core::{
    compute_image_sha256, eject_drive, flash_and_verify_detailed, image_file_size, inspect_image,
    is_image_on_drive, is_valid_sha256_hex, list_safe_usb_drives, normalize_sha256_input,
    reset_and_format_drive_with_scheme, windows_iso::WIN_ISO_OVERHEAD_BYTES, ImageMetadata,
    PartitionScheme, UsbDrive, VerifyMode, WindowsEdition, WindowsUnattendConfig,
};
use eframe::egui::{self, Color32, CursorIcon, Pos2, Rect, RichText, Sense, Shape, Stroke, Vec2};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const BG_APP: Color32 = Color32::from_rgb(11, 15, 25);
const BG_CARD: Color32 = Color32::from_rgb(20, 27, 45);
const BG_TERMINAL: Color32 = Color32::from_rgb(7, 10, 18);
const BG_SELECTED: Color32 = Color32::from_rgb(23, 43, 97);
const BORDER_DIM: Color32 = Color32::from_rgb(40, 52, 78);
const ACCENT_PRIMARY: Color32 = Color32::from_rgb(59, 130, 246);
const ACCENT_GLOW: Color32 = Color32::from_rgb(96, 165, 250);
const ACCENT_SUCCESS: Color32 = Color32::from_rgb(16, 185, 129);
const ACCENT_WARN: Color32 = Color32::from_rgb(245, 158, 11);
const ACCENT_DANGER: Color32 = Color32::from_rgb(239, 68, 68);
const TEXT_MAIN: Color32 = Color32::from_rgb(248, 250, 252);
const TEXT_SUB: Color32 = Color32::from_rgb(148, 163, 184);
const TEXT_DIM: Color32 = Color32::from_rgb(100, 116, 139);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnattendTab {
    Basic,
    Advanced,
    AutoPilot,
    XmlPreview,
}

struct SleepInhibitor {
    #[cfg(unix)]
    child: Option<std::process::Child>,
}

impl SleepInhibitor {
    fn acquire() -> Self {
        #[cfg(target_os = "macos")]
        {
            let pid = std::process::id().to_string();
            let child = std::process::Command::new("caffeinate")
                .args(["-di", "-w", &pid])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .ok();
            Self { child }
        }
        #[cfg(target_os = "linux")]
        {
            let child = std::process::Command::new("systemd-inhibit")
                .args([
                    "--what=idle:sleep",
                    "--who=BootLite",
                    "--why=Flashing USB drive",
                    "sleep",
                    "3600",
                ])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .ok();
            Self { child }
        }
        #[cfg(target_os = "windows")]
        {
            #[link(name = "kernel32")]
            extern "system" {
                fn SetThreadExecutionState(es_flags: u32) -> u32;
            }
            unsafe {
                let _ = SetThreadExecutionState(0x80000041);
            }
            Self {}
        }
    }
}

impl Drop for SleepInhibitor {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        #[cfg(target_os = "windows")]
        {
            #[link(name = "kernel32")]
            extern "system" {
                fn SetThreadExecutionState(es_flags: u32) -> u32;
            }
            unsafe {
                let _ = SetThreadExecutionState(0x80000000);
            }
        }
    }
}

fn is_elevated() -> bool {
    #[cfg(unix)]
    unsafe {
        libc::geteuid() == 0
    }
    #[cfg(windows)]
    {
        #[link(name = "shell32")]
        extern "system" {
            fn IsUserAnAdmin() -> i32;
        }
        unsafe { IsUserAnAdmin() != 0 }
    }
}

#[cfg(target_os = "macos")]
fn escape_applescript_shell_arg(s: &str) -> String {
    let shell_single = format!("'{}'", s.replace('\'', "'\"'\"'"));
    shell_single.replace('\\', "\\\\").replace('"', "\\\"")
}

fn relaunch_elevated(image_arg: Option<&PathBuf>) -> anyhow::Result<()> {
    #[cfg(target_os = "macos")]
    {
        let exe = std::env::current_exe()?;
        let uid = unsafe { libc::getuid() };
        let exe_escaped = escape_applescript_shell_arg(&exe.to_string_lossy());
        let script = match image_arg {
            Some(img) => {
                let img_escaped = escape_applescript_shell_arg(&img.to_string_lossy());
                format!(
                    "do shell script \"SUDO_UID={} {} {} > /dev/null 2>&1 &\" with administrator privileges",
                    uid, exe_escaped, img_escaped
                )
            }
            None => format!(
                "do shell script \"SUDO_UID={} {} > /dev/null 2>&1 &\" with administrator privileges",
                uid, exe_escaped
            ),
        };
        let status = std::process::Command::new("osascript")
            .args(["-e", &script])
            .status()?;
        if status.success() {
            std::process::exit(0);
        } else {
            anyhow::bail!("Administrator authentication was cancelled.");
        }
    }

    #[cfg(target_os = "linux")]
    {
        let exe = std::env::current_exe()?;
        let mut cmd = std::process::Command::new("pkexec");
        cmd.arg("env");
        for key in [
            "DISPLAY",
            "WAYLAND_DISPLAY",
            "XAUTHORITY",
            "XDG_RUNTIME_DIR",
            "DBUS_SESSION_BUS_ADDRESS",
        ] {
            if let Ok(val) = std::env::var(key) {
                cmd.arg(format!("{}={}", key, val));
            }
        }
        cmd.arg(exe);
        if let Some(img) = image_arg {
            cmd.arg(img);
        }
        if cmd.spawn().is_ok() {
            std::process::exit(0);
        } else {
            anyhow::bail!("Failed to launch elevated session via pkexec.");
        }
    }

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "shell32")]
        extern "system" {
            fn ShellExecuteW(
                hwnd: *mut std::ffi::c_void,
                lp_operation: *const u16,
                lp_file: *const u16,
                lp_parameters: *const u16,
                lp_directory: *const u16,
                n_show_cmd: i32,
            ) -> isize;
        }
        let exe = std::env::current_exe()?;
        let verb: Vec<u16> = std::ffi::OsStr::new("runas")
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let file: Vec<u16> = exe
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let params: Vec<u16> = image_arg
            .map(|p| format!("\"{}\"", p.display()))
            .unwrap_or_default()
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let params_ptr = if image_arg.is_some() {
            params.as_ptr()
        } else {
            std::ptr::null()
        };
        let res = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                verb.as_ptr(),
                file.as_ptr(),
                params_ptr,
                std::ptr::null(),
                1,
            )
        };
        if res > 32 {
            std::process::exit(0);
        } else {
            anyhow::bail!("Administrator UAC prompt was cancelled.");
        }
    }
}

fn format_bytes(bytes: u64) -> String {
    let mb = bytes as f64 / (1024.0 * 1024.0);
    if mb >= 1024.0 {
        format!("{:.2} GB", mb / 1024.0)
    } else {
        format!("{:.1} MB", mb)
    }
}

fn format_duration(secs: u64) -> String {
    let mins = secs / 60;
    let rem_secs = secs % 60;
    if mins >= 60 {
        let hours = mins / 60;
        format!("{:02}:{:02}:{:02}", hours, mins % 60, rem_secs)
    } else {
        format!("{:02}:{:02}", mins, rem_secs)
    }
}

fn truncate_middle(text: &str, max_chars: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars || max_chars < 12 {
        return text.to_string();
    }
    let head = (max_chars - 3) / 2;
    let tail = max_chars - 3 - head;
    let start: String = chars[..head].iter().collect();
    let end: String = chars[chars.len() - tail..].iter().collect();
    format!("{}...{}", start, end)
}

fn now_timestamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let s = secs % 60;
    let m = (secs / 60) % 60;
    let h = (secs / 3600) % 24;
    format!("{:02}:{:02}:{:02}", h, m, s)
}

fn push_log(logs: &Arc<Mutex<Vec<String>>>, msg: impl Into<String>) {
    let entry = format!("[{}] {}", now_timestamp(), msg.into());
    if let Ok(mut guard) = logs.lock() {
        guard.push(entry);
    }
}

fn open_external_url(url: &str) {
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(url).spawn();
    }
    #[cfg(target_os = "linux")]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("rundll32").args(["url.dll,FileProtocolHandler", url]).spawn();
    }
}

fn os_io_mode_description() -> &'static str {
    if cfg!(target_os = "macos") {
        "macOS Raw Character Device (/dev/rdiskN) + F_NOCACHE / F_FULLFSYNC"
    } else if cfg!(target_os = "linux") {
        "Linux /sys/block Direct + flock(LOCK_EX) udev Inhibitor + BLKFLSBUF"
    } else {
        "Windows Win32 PhysicalDrive + 4MB/8MB Burst Stream + Auto-Clean"
    }
}

fn draw_brand_logo(ui: &mut egui::Ui) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(38.0, 38.0), Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, 10.0, Color32::from_rgb(29, 78, 216));
    p.rect_stroke(rect, 10.0, Stroke::new(1.0_f32, ACCENT_GLOW));

    let c = rect.center();
    let bolt = vec![
        Pos2::new(c.x + 2.0, c.y - 11.0),
        Pos2::new(c.x - 7.0, c.y + 1.0),
        Pos2::new(c.x - 1.0, c.y + 1.0),
        Pos2::new(c.x - 3.0, c.y + 11.0),
        Pos2::new(c.x + 7.0, c.y - 1.0),
        Pos2::new(c.x + 1.0, c.y - 1.0),
    ];
    p.add(Shape::convex_polygon(bolt, Color32::WHITE, Stroke::NONE));
}

fn draw_disc_icon(ui: &mut egui::Ui, active: bool) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(40.0, 40.0), Sense::hover());
    let p = ui.painter();
    let tint = if active {
        Color32::from_rgb(30, 58, 138)
    } else {
        Color32::from_rgb(30, 41, 59)
    };
    let fg = if active { ACCENT_GLOW } else { TEXT_SUB };

    p.rect_filled(rect, 10.0, tint);
    let c = rect.center();
    p.circle_stroke(c, 12.0, Stroke::new(2.0_f32, fg));
    p.circle_stroke(c, 4.0, Stroke::new(1.5_f32, fg));
}

fn draw_usb_icon(ui: &mut egui::Ui, active: bool) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(38.0, 38.0), Sense::hover());
    let p = ui.painter();
    let tint = if active {
        Color32::from_rgb(30, 58, 138)
    } else {
        Color32::from_rgb(30, 41, 59)
    };
    let fg = if active { ACCENT_GLOW } else { TEXT_SUB };

    p.rect_filled(rect, 10.0, tint);
    let c = rect.center();
    let head = Rect::from_center_size(Pos2::new(c.x, c.y - 8.0), Vec2::new(10.0, 6.0));
    p.rect_stroke(head, 1.0, Stroke::new(1.6_f32, fg));
    let body = Rect::from_center_size(Pos2::new(c.x, c.y + 3.0), Vec2::new(14.0, 16.0));
    p.rect_stroke(body, 3.0, Stroke::new(1.8_f32, fg));
    p.circle_filled(
        Pos2::new(c.x, c.y + 6.0),
        2.0,
        if active { ACCENT_SUCCESS } else { fg },
    );
}

fn draw_toggle_switch(ui: &mut egui::Ui, on: &mut bool) -> egui::Response {
    let desired_size = Vec2::new(34.0, 18.0);
    let (rect, mut response) = ui.allocate_exact_size(desired_size, Sense::click());
    if response.clicked() {
        *on = !*on;
        response.mark_changed();
    }
    if response.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    let how_on = ui.ctx().animate_bool_responsive(response.id, *on);
    let bg_color = if *on {
        ACCENT_PRIMARY
    } else {
        Color32::from_rgb(51, 65, 85)
    };
    let radius = 0.5 * rect.height();
    ui.painter().rect_filled(rect, radius, bg_color);
    let circle_x = egui::lerp((rect.left() + radius)..=(rect.right() - radius), how_on);
    let center = Pos2::new(circle_x, rect.center().y);
    ui.painter()
        .circle_filled(center, radius - 2.5, Color32::WHITE);
    response
}

fn draw_pill(ui: &mut egui::Ui, text: &str, bg: Color32, fg: Color32) {
    egui::Frame::default()
        .fill(bg)
        .rounding(5.0)
        .inner_margin(egui::Margin::symmetric(7.0, 3.0))
        .show(ui, |ui| {
            ui.label(RichText::new(text).size(10.5).strong().color(fg));
        });
}

fn small_slate_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    let btn = egui::Button::new(RichText::new(text).size(11.0).color(TEXT_MAIN))
        .fill(Color32::from_rgb(30, 41, 59))
        .stroke(Stroke::new(1.0_f32, BORDER_DIM))
        .rounding(6.0);
    let resp = ui.add(btn);
    if resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    resp
}

fn build_window_icon() -> egui::IconData {
    let (w, h) = (64, 64);
    let mut rgba = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            let dx = (x as f32 - 31.5).abs();
            let dy = (y as f32 - 31.5).abs();
            let dist = ((dx / 28.0).powi(4) + (dy / 28.0).powi(4)).powf(0.25);
            if dist > 1.0 {
                rgba.extend_from_slice(&[0, 0, 0, 0]);
            } else {
                let nx = (x as f32 - 32.0) / 18.0;
                let ny = (y as f32 - 32.0) / 18.0;
                let in_bolt = ((-0.85..=0.08).contains(&ny)
                    && nx >= -0.55 + (ny + 0.08) * 0.65
                    && nx <= 0.15 - (ny + 0.08) * 0.35)
                    || ((-0.08..=0.85).contains(&ny)
                        && nx <= 0.55 - (ny - 0.08) * 0.65
                        && nx >= -0.15 + (ny - 0.08) * 0.35);
                if in_bolt {
                    rgba.extend_from_slice(&[255, 255, 255, 255]);
                } else if dist > 0.92 {
                    rgba.extend_from_slice(&[59, 130, 246, 255]);
                } else {
                    let t = 1.0 - (y as f32 / h as f32);
                    rgba.extend_from_slice(&[
                        (15.0 + t * 20.0) as u8,
                        (28.0 + t * 55.0) as u8,
                        (75.0 + t * 135.0) as u8,
                        255,
                    ]);
                }
            }
        }
    }
    egui::IconData {
        rgba,
        width: w,
        height: h,
    }
}

#[cfg(target_os = "windows")]
fn show_windows_fatal_dialog(title: &str, body: &str) {
    #[link(name = "user32")]
    extern "system" {
        fn MessageBoxW(
            hwnd: *mut std::ffi::c_void,
            lp_text: *const u16,
            lp_caption: *const u16,
            u_type: u32,
        ) -> i32;
    }
    const MB_OK_ICONERROR: u32 = 0x00000010;
    let w_title: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    let w_body: Vec<u16> = body.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let _ = MessageBoxW(
            std::ptr::null_mut(),
            w_body.as_ptr(),
            w_title.as_ptr(),
            MB_OK_ICONERROR,
        );
    }
}

#[cfg(target_os = "windows")]
fn install_windows_panic_hook() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        prev(info);
        show_windows_fatal_dialog(
            "BootLite Startup Error",
            &format!("BootLite encountered an unexpected error:\n\n{}", info),
        );
    }));
}

fn make_native_options(
    renderer: eframe::Renderer,
    hardware_acceleration: eframe::HardwareAcceleration,
) -> eframe::NativeOptions {
    eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([880.0, 640.0])
            .with_min_inner_size([680.0, 500.0])
            .with_resizable(true)
            .with_drag_and_drop(true)
            .with_icon(std::sync::Arc::new(build_window_icon())),
        renderer,
        hardware_acceleration,
        ..Default::default()
    }
}

fn configure_style(ctx: &egui::Context) {
    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = Vec2::new(8.0, 6.0);
    style.spacing.button_padding = Vec2::new(10.0, 5.0);
    style.spacing.scroll.floating = false;
    style.spacing.scroll.bar_width = 10.0;
    style.spacing.scroll.handle_min_length = 28.0;
    style.spacing.scroll.bar_inner_margin = 2.0;
    style.spacing.scroll.bar_outer_margin = 2.0;
    style.spacing.scroll.foreground_color = true;

    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = BG_APP;
    visuals.window_fill = BG_CARD;
    visuals.window_rounding = 12.0.into();
    visuals.widgets.noninteractive.bg_fill = BG_CARD;
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, TEXT_MAIN);
    visuals.widgets.noninteractive.rounding = egui::Rounding::same(8.0);
    visuals.widgets.inactive.bg_fill = Color32::from_rgb(30, 41, 59);
    visuals.widgets.inactive.weak_bg_fill = Color32::from_rgb(30, 41, 59);
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(51, 65, 85));
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, TEXT_MAIN);
    visuals.widgets.inactive.rounding = 7.0.into();
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(37, 99, 235);
    visuals.widgets.hovered.weak_bg_fill = Color32::from_rgb(37, 99, 235);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.5_f32, Color32::from_rgb(96, 165, 250));
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.5_f32, Color32::WHITE);
    visuals.widgets.hovered.expansion = 1.0;
    visuals.widgets.hovered.rounding = 7.0.into();
    visuals.widgets.active.bg_fill = ACCENT_PRIMARY;
    visuals.widgets.active.weak_bg_fill = Color32::from_rgb(29, 78, 216);
    visuals.widgets.active.bg_stroke = Stroke::new(1.5_f32, Color32::WHITE);
    visuals.widgets.active.rounding = 7.0.into();
    visuals.selection.bg_fill = Color32::from_rgb(37, 99, 235);
    visuals.selection.stroke = Stroke::new(1.0_f32, Color32::WHITE);
    style.visuals = visuals;
    ctx.set_style(style);
}

fn launch_with_backend(
    renderer: eframe::Renderer,
    hardware_acceleration: eframe::HardwareAcceleration,
) -> eframe::Result<()> {
    let options = make_native_options(renderer, hardware_acceleration);
    eframe::run_native(
        "BootLite",
        options,
        Box::new(|cc| {
            configure_style(&cc.egui_ctx);
            Ok(Box::new(BootLiteApp::new()))
        }),
    )
}

fn main() -> eframe::Result<()> {
    #[cfg(target_os = "windows")]
    {
        install_windows_panic_hook();
        let backends = [
            (
                "DirectX12 / WGPU",
                eframe::Renderer::Wgpu,
                eframe::HardwareAcceleration::Preferred,
            ),
            (
                "OpenGL (Hardware)",
                eframe::Renderer::Glow,
                eframe::HardwareAcceleration::Preferred,
            ),
            (
                "OpenGL (Software)",
                eframe::Renderer::Glow,
                eframe::HardwareAcceleration::Off,
            ),
        ];
        let mut errors = Vec::new();
        for (name, renderer, hw) in backends {
            match launch_with_backend(renderer, hw) {
                Ok(()) => return Ok(()),
                Err(err) => {
                    errors.push(format!("{}: {}", name, err));
                }
            }
        }
        let msg = format!(
            "Unable to initialize any graphics backend for BootLite:\n\n{}",
            errors.join("\n")
        );
        show_windows_fatal_dialog("BootLite Failed to Start", &msg);
        Err(eframe::Error::AppCreation(msg.into()))
    }

    #[cfg(not(target_os = "windows"))]
    {
        match launch_with_backend(
            eframe::Renderer::Glow,
            eframe::HardwareAcceleration::Preferred,
        ) {
            Ok(()) => Ok(()),
            Err(_) => launch_with_backend(
                eframe::Renderer::Glow,
                eframe::HardwareAcceleration::Off,
            ),
        }
    }
}

#[derive(Clone)]
enum JobStatus {
    Idle,
    Running {
        phase: String,
        progress: f32,
        speed_mbps: f64,
        bytes_done: u64,
        total_bytes: u64,
        elapsed_secs: u64,
        eta_secs: Option<u64>,
    },
    Success {
        hash: String,
        elapsed_secs: u64,
        ejected: bool,
    },
    ResetSuccess {
        drive_name: String,
        elapsed_secs: u64,
    },
    Error(String),
}

type DrivePollResult = (bool, Vec<UsbDrive>, Vec<bool>);

struct BootLiteApp {
    image_path: Option<PathBuf>,
    image_size: u64,
    image_meta: Option<ImageMetadata>,
    expected_sha256: String,
    drives: Vec<UsbDrive>,
    drive_has_source: Vec<bool>,
    selected_drive_idx: Option<usize>,
    allow_virtual: bool,
    auto_eject: bool,
    partition_scheme: PartitionScheme,
    verify_mode: VerifyMode,
    unattend_config: WindowsUnattendConfig,
    show_about_modal: bool,
    show_unattend_modal: bool,
    unattend_tab: UnattendTab,
    show_confirm_modal: bool,
    show_reset_modal: bool,
    show_exit_modal: bool,
    allow_close: bool,
    show_log_drawer: bool,
    has_root: bool,
    last_hotplug_poll: Instant,
    poll_rx: Option<mpsc::Receiver<DrivePollResult>>,
    poll_in_flight: bool,
    cancel_flag: Arc<AtomicBool>,
    status: Arc<Mutex<JobStatus>>,
    logs: Arc<Mutex<Vec<String>>>,
}

impl BootLiteApp {
    fn new() -> Self {
        let has_root = is_elevated();
        let logs = Arc::new(Mutex::new(Vec::new()));

        push_log(&logs, "BootLite v0.6.9 initialized — Hardware Safety Locks ACTIVE");
        push_log(&logs, format!("I/O Backend: {}", os_io_mode_description()));
        if has_root {
            push_log(&logs, "Privilege Check: Running with Administrator / Root raw disk access");
        } else {
            push_log(
                &logs,
                "Privilege Check: Running as standard user (Click 'Unlock Admin Access' to flash)",
            );
        }

        let mut app = Self {
            image_path: None,
            image_size: 0,
            image_meta: None,
            expected_sha256: String::new(),
            drives: Vec::new(),
            drive_has_source: Vec::new(),
            selected_drive_idx: None,
            allow_virtual: false,
            auto_eject: false,
            partition_scheme: PartitionScheme::Auto,
            verify_mode: VerifyMode::Fast,
            unattend_config: WindowsUnattendConfig::default(),
            show_about_modal: false,
            show_unattend_modal: false,
            unattend_tab: UnattendTab::Basic,
            show_confirm_modal: false,
            show_reset_modal: false,
            show_exit_modal: false,
            allow_close: false,
            show_log_drawer: true,
            has_root,
            last_hotplug_poll: Instant::now(),
            poll_rx: None,
            poll_in_flight: false,
            cancel_flag: Arc::new(AtomicBool::new(false)),
            status: Arc::new(Mutex::new(JobStatus::Idle)),
            logs,
        };
        app.refresh_drives(true);
        if let Some(arg_path) = std::env::args_os().nth(1) {
            let p = PathBuf::from(arg_path);
            if p.is_file() {
                app.set_image(p);
            }
        }
        app
    }

    fn recompute_drive_source_flags(&mut self) {
        self.drive_has_source = self
            .drives
            .iter()
            .map(|d| {
                self.image_path
                    .as_ref()
                    .map(|p| is_image_on_drive(p, d))
                    .unwrap_or(false)
            })
            .collect();
    }

    fn set_image(&mut self, path: PathBuf) {
        if path.is_dir() {
            push_log(
                &self.logs,
                format!(
                    "[WARN] Rejected directory '{}': Please select a disk image file (.iso, .img, .dmg, .gz, .bz2, .xz, .zst)",
                    path.display()
                ),
            );
            return;
        }

        self.image_size = image_file_size(&path).unwrap_or(0);
        if self.image_size == 0 {
            push_log(
                &self.logs,
                format!("[ERROR] Selected file '{}' is empty (0 bytes) or unreadable", path.display()),
            );
            return;
        }

        match inspect_image(&path) {
            Ok(meta) => {
                push_log(
                    &self.logs,
                    format!(
                        "Loaded '{}' ({}) — {} | Format: {}",
                        path.display(),
                        format_bytes(meta.file_size),
                        meta.scheme,
                        meta.compression
                    ),
                );
                if meta.is_windows_udf_iso {
                    push_log(
                        &self.logs,
                        "Windows 10/11 ISO detected -> AutoPilot Hardware Hash Extractor (\\AutoPilot\\) & Unattended Setup Studio ready",
                    );
                }
                if let Some(warn) = &meta.warning {
                    push_log(&self.logs, format!("[WARN] {}", warn));
                }
                self.image_meta = Some(meta);
            }
            Err(e) => {
                push_log(
                    &self.logs,
                    format!("[WARN] Could not inspect image header: {:#}", e),
                );
                self.image_meta = None;
            }
        }

        self.image_path = Some(path);
        self.recompute_drive_source_flags();
    }

    fn browse_image(&mut self) {
        if let Some(path) = rfd::FileDialog::new()
            .add_filter(
                "Bootable Disk Images",
                &[
                    "iso", "img", "dmg", "raw", "bin", "gz", "gzip", "bz2", "bzip2", "xz",
                    "lzma", "zst", "zstd",
                ],
            )
            .add_filter("All Files (*)", &["*"])
            .pick_file()
        {
            self.set_image(path);
        }
    }

    fn apply_drive_scan(&mut self, drives: Vec<UsbDrive>, has_source: Vec<bool>, force_log: bool) {
        let prev_ids: Vec<String> = self.drives.iter().map(|d| d.id.clone()).collect();
        let selected_id = self
            .selected_drive_idx
            .and_then(|idx| self.drives.get(idx))
            .map(|d| d.id.clone());

        self.drives = drives;
        self.drive_has_source = has_source;
        let new_ids: Vec<String> = self.drives.iter().map(|d| d.id.clone()).collect();
        let changed = prev_ids != new_ids;

        if self.drives.is_empty() {
            self.selected_drive_idx = None;
            if force_log || changed {
                push_log(
                    &self.logs,
                    format!(
                        "Bus scan: 0 external drives connected (virtual_disks={})",
                        self.allow_virtual
                    ),
                );
            }
        } else {
            if let Some(prev_sel) = selected_id {
                self.selected_drive_idx = self
                    .drives
                    .iter()
                    .position(|d| d.id == prev_sel)
                    .or(Some(0));
            } else {
                self.selected_drive_idx = Some(0);
            }

            if force_log || changed {
                push_log(
                    &self.logs,
                    format!(
                        "Bus scan: {} safe target drive(s) ready",
                        self.drives.len()
                    ),
                );
            }
        }
        self.last_hotplug_poll = Instant::now();
    }

    fn refresh_drives(&mut self, force_log: bool) {
        let drives = list_safe_usb_drives(self.allow_virtual).unwrap_or_default();
        let has_source = drives
            .iter()
            .map(|d| {
                self.image_path
                    .as_ref()
                    .map(|p| is_image_on_drive(p, d))
                    .unwrap_or(false)
            })
            .collect();
        self.apply_drive_scan(drives, has_source, force_log);
    }

    fn poll_drives_async(&mut self) {
        if self.poll_in_flight {
            return;
        }
        let allow_virtual = self.allow_virtual;
        let image_path = self.image_path.clone();
        let (tx, rx) = mpsc::channel();
        self.poll_rx = Some(rx);
        self.poll_in_flight = true;
        self.last_hotplug_poll = Instant::now();

        thread::spawn(move || {
            let drives = list_safe_usb_drives(allow_virtual).unwrap_or_default();
            let has_source = drives
                .iter()
                .map(|d| {
                    image_path
                        .as_ref()
                        .map(|p| is_image_on_drive(p, d))
                        .unwrap_or(false)
                })
                .collect();
            let _ = tx.send((allow_virtual, drives, has_source));
        });
    }

    fn start_file_hash_check(&mut self) {
        let Some(image_path) = self.image_path.clone() else { return };
        let expected_opt = normalize_sha256_input(&self.expected_sha256);
        if let Some(ref exp) = expected_opt {
            if !is_valid_sha256_hex(exp) {
                let msg = format!(
                    "Invalid Expected SHA-256 format '{}' (must be 64 hexadecimal characters)",
                    exp
                );
                push_log(&self.logs, format!("[ERROR] {}", msg));
                *self.status.lock().unwrap() = JobStatus::Error(msg);
                return;
            }
        }
        self.show_log_drawer = true;

        self.cancel_flag.store(false, Ordering::Relaxed);
        let cancel_clone = Arc::clone(&self.cancel_flag);
        let status_clone = Arc::clone(&self.status);
        let logs_clone = Arc::clone(&self.logs);

        push_log(
            &logs_clone,
            format!("Computing SHA-256 checksum of '{}'...", image_path.display()),
        );

        *status_clone.lock().unwrap() = JobStatus::Running {
            phase: "Computing file SHA-256...".into(),
            progress: 0.0,
            speed_mbps: 0.0,
            bytes_done: 0,
            total_bytes: 1,
            elapsed_secs: 0,
            eta_secs: None,
        };

        thread::spawn(move || {
            let start = Instant::now();
            let res = compute_image_sha256(&image_path, Some(&cancel_clone), |prog| {
                let fraction =
                    (prog.bytes_processed as f32 / prog.total_bytes as f32).clamp(0.0, 1.0);
                let elapsed_secs = start.elapsed().as_secs();
                let eta_secs =
                    if prog.speed_mbps > 0.1 && prog.total_bytes > prog.bytes_processed {
                        let rem_mb =
                            (prog.total_bytes - prog.bytes_processed) as f64 / (1024.0 * 1024.0);
                        Some((rem_mb / prog.speed_mbps).round() as u64)
                    } else {
                        None
                    };
                *status_clone.lock().unwrap() = JobStatus::Running {
                    phase: prog.phase.to_string(),
                    progress: fraction,
                    speed_mbps: prog.speed_mbps,
                    bytes_done: prog.bytes_processed,
                    total_bytes: prog.total_bytes,
                    elapsed_secs,
                    eta_secs,
                };
            });

            match res {
                Ok(file_hash) => {
                    push_log(&logs_clone, format!("File SHA-256: {}", file_hash));
                    if let Some(exp) = expected_opt {
                        if exp == file_hash {
                            push_log(
                                &logs_clone,
                                "[OK] File SHA-256 matches your expected checksum!",
                            );
                            *status_clone.lock().unwrap() = JobStatus::Idle;
                        } else {
                            let msg = format!(
                                "File SHA-256 mismatch! Expected: {}, Actual: {}",
                                exp, file_hash
                            );
                            push_log(&logs_clone, format!("[ERROR] {}", msg));
                            *status_clone.lock().unwrap() = JobStatus::Error(msg);
                        }
                    } else {
                        push_log(
                            &logs_clone,
                            "[OK] File SHA-256 computed (paste a checksum above to compare).",
                        );
                        *status_clone.lock().unwrap() = JobStatus::Idle;
                    }
                }
                Err(e) => {
                    let msg = format!("{:#}", e);
                    push_log(&logs_clone, format!("[ERROR] {}", msg));
                    *status_clone.lock().unwrap() = JobStatus::Error(msg);
                }
            }
        });
    }

    fn start_reset_drive(&mut self) {
        let Some(idx) = self.selected_drive_idx else { return };
        let Some(drive) = self.drives.get(idx).cloned() else { return };
        let scheme = self.partition_scheme;

        let status_clone = Arc::clone(&self.status);
        let logs_clone = Arc::clone(&self.logs);

        push_log(&logs_clone, "────────────────────────────────────────────────────────");
        push_log(
            &logs_clone,
            format!(
                "RESETTING & FORMATTING USB -> {} ({}) [{}] ({})",
                drive.model,
                drive.id,
                format_bytes(drive.size_bytes),
                scheme.label()
            ),
        );

        *status_clone.lock().unwrap() = JobStatus::Running {
            phase: format!("Wiping & formatting {} as ExFAT...", drive.id),
            progress: 0.5,
            speed_mbps: 0.0,
            bytes_done: drive.size_bytes / 2,
            total_bytes: drive.size_bytes,
            elapsed_secs: 0,
            eta_secs: None,
        };

        thread::spawn(move || {
            let start = Instant::now();
            match reset_and_format_drive_with_scheme(&drive, "BOOTLITE", scheme) {
                Ok(()) => {
                    let elapsed = start.elapsed().as_secs();
                    push_log(
                        &logs_clone,
                        format!(
                            "[OK] Restored {} ({}) to full-capacity ExFAT volume 'BOOTLITE'",
                            drive.model, drive.id
                        ),
                    );
                    *status_clone.lock().unwrap() = JobStatus::ResetSuccess {
                        drive_name: format!("{} ({})", drive.model, drive.id),
                        elapsed_secs: elapsed,
                    };
                }
                Err(e) => {
                    let msg = format!("{:#}", e);
                    push_log(&logs_clone, format!("[ERROR] {}", msg));
                    *status_clone.lock().unwrap() = JobStatus::Error(msg);
                }
            }
        });
    }

    fn start_flash(&mut self) {
        let Some(image_path) = self.image_path.clone() else { return };
        let Some(idx) = self.selected_drive_idx else { return };
        let Some(drive) = self.drives.get(idx).cloned() else { return };
        let expected_opt = normalize_sha256_input(&self.expected_sha256);
        if let Some(ref exp) = expected_opt {
            if !is_valid_sha256_hex(exp) {
                let msg = format!(
                    "Invalid Expected SHA-256 format '{}' (must be 64 hexadecimal characters)",
                    exp
                );
                push_log(&self.logs, format!("[ERROR] {}", msg));
                *self.status.lock().unwrap() = JobStatus::Error(msg);
                return;
            }
        }
        let should_eject = self.auto_eject;
        let scheme = self.partition_scheme;
        let vmode = self.verify_mode;
        let is_win_iso = self
            .image_meta
            .as_ref()
            .map(|m| m.is_windows_udf_iso)
            .unwrap_or(false);
        let unattend_cfg = self.unattend_config.clone();

        self.cancel_flag.store(false, Ordering::Relaxed);
        let cancel_clone = Arc::clone(&self.cancel_flag);
        let status_clone = Arc::clone(&self.status);
        let logs_clone = Arc::clone(&self.logs);

        push_log(&logs_clone, "────────────────────────────────────────────────────────");
        push_log(
            &logs_clone,
            format!(
                "STARTING FLASH JOB -> Target: {} ({}) [{}] | Scheme: {} | Verify: {}",
                drive.model,
                drive.id,
                format_bytes(drive.size_bytes),
                scheme.label(),
                vmode.label()
            ),
        );
        if is_win_iso && unattend_cfg.extract_autopilot_hash {
            push_log(
                &logs_clone,
                "AutoPilot Hash Extractor ACTIVE -> Provisioning \\AutoPilot\\Extract-AutoPilotHash.ps1 on USB",
            );
        }
        if is_win_iso && unattend_cfg.should_inject_unattend() {
            push_log(
                &logs_clone,
                format!(
                    "Unattended Windows Setup ACTIVE -> Injecting autounattend.xml ({} features enabled)",
                    unattend_cfg.active_tweak_count()
                ),
            );
        }
        push_log(
            &logs_clone,
            format!(
                "Target Raw Device Node: {} (Bus: {})",
                drive.raw_device_path.display(),
                drive.bus
            ),
        );

        *status_clone.lock().unwrap() = JobStatus::Running {
            phase: "Unmounting & preparing target drive...".into(),
            progress: 0.0,
            speed_mbps: 0.0,
            bytes_done: 0,
            total_bytes: 1,
            elapsed_secs: 0,
            eta_secs: None,
        };

        thread::spawn(move || {
            let _sleep_guard = SleepInhibitor::acquire();
            let job_start = Instant::now();
            let mut last_phase = String::new();
            let mut last_logged_bucket: u64 = 0;

            let result = flash_and_verify_detailed(
                &image_path,
                &drive,
                scheme,
                vmode,
                if is_win_iso { Some(&unattend_cfg) } else { None },
                expected_opt.as_deref(),
                Some(&cancel_clone),
                |prog| {
                    let fraction = if prog.total_bytes > 0 {
                        (prog.bytes_processed as f32 / prog.total_bytes as f32).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };

                    let elapsed_secs = job_start.elapsed().as_secs();
                    let eta_secs =
                        if prog.speed_mbps > 0.08 && prog.total_bytes > prog.bytes_processed {
                            let rem_mb = (prog.total_bytes - prog.bytes_processed) as f64
                                / (1024.0 * 1024.0);
                            Some((rem_mb / prog.speed_mbps).round() as u64)
                        } else {
                            None
                        };

                    if prog.phase != last_phase {
                        last_phase = prog.phase.to_string();
                        last_logged_bucket = 0;
                        push_log(&logs_clone, format!("Phase: {}", last_phase));
                    }

                    let pct = (fraction * 100.0) as u64;
                    let bucket = pct / 25;
                    if bucket > last_logged_bucket && bucket <= 4 && prog.bytes_processed > 0 {
                        last_logged_bucket = bucket;
                        push_log(
                            &logs_clone,
                            format!(
                                "{} -> {}% ({} / {}) @ {:.1} MB/s",
                                last_phase,
                                bucket * 25,
                                format_bytes(prog.bytes_processed),
                                format_bytes(prog.total_bytes),
                                prog.speed_mbps
                            ),
                        );
                    }

                    *status_clone.lock().unwrap() = JobStatus::Running {
                        phase: prog.phase.to_string(),
                        progress: fraction,
                        speed_mbps: prog.speed_mbps,
                        bytes_done: prog.bytes_processed,
                        total_bytes: prog.total_bytes,
                        elapsed_secs,
                        eta_secs,
                    };
                },
            );

            let total_elapsed = job_start.elapsed().as_secs();
            match result {
                Ok(outcome) => {
                    push_log(&logs_clone, format!("Stream SHA-256: {}", outcome.stream_sha256));
                    if let Some(ref src_hash) = outcome.source_file_sha256 {
                        if src_hash != &outcome.stream_sha256 {
                            push_log(&logs_clone, format!("Source SHA-256: {}", src_hash));
                        }
                    }
                    if expected_opt.is_some() {
                        push_log(
                            &logs_clone,
                            "[OK] Flashed image matches your expected SHA-256 checksum!",
                        );
                    }

                    let mut ejected = false;
                    if should_eject && eject_drive(&drive).is_ok() {
                        ejected = true;
                        push_log(
                            &logs_clone,
                            format!("[OK] Safely powered off & ejected {}", drive.id),
                        );
                    }

                    push_log(
                        &logs_clone,
                        format!(
                            "[OK] Flash & verification completed in {}",
                            format_duration(total_elapsed)
                        ),
                    );
                    *status_clone.lock().unwrap() = JobStatus::Success {
                        hash: outcome.stream_sha256,
                        elapsed_secs: total_elapsed,
                        ejected,
                    };
                }
                Err(err) => {
                    let err_msg = format!("{:#}", err);
                    push_log(&logs_clone, format!("[ERROR] {}", err_msg));
                    *status_clone.lock().unwrap() = JobStatus::Error(err_msg);
                }
            }
        });
    }
}

impl eframe::App for BootLiteApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let current_status = self.status.lock().unwrap().clone();
        let is_running = matches!(current_status, JobStatus::Running { .. });
        let is_hovering_file = !is_running && ctx.input(|i| !i.raw.hovered_files.is_empty());

        if ctx.input(|i| i.viewport().close_requested()) && is_running && !self.allow_close {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.show_exit_modal = true;
        }

        if is_running {
            ctx.request_repaint();
        } else {
            if let Some(rx) = &self.poll_rx {
                match rx.try_recv() {
                    Ok((poll_virtual, drives, has_source)) => {
                        self.poll_in_flight = false;
                        self.poll_rx = None;
                        if poll_virtual == self.allow_virtual {
                            self.apply_drive_scan(drives, has_source, false);
                        }
                    }
                    Err(mpsc::TryRecvError::Disconnected) => {
                        self.poll_in_flight = false;
                        self.poll_rx = None;
                    }
                    Err(mpsc::TryRecvError::Empty) => {}
                }
            }
            if !self.poll_in_flight
                && self.last_hotplug_poll.elapsed() >= Duration::from_millis(2500)
            {
                self.poll_drives_async();
            }
            ctx.request_repaint_after(Duration::from_millis(1000));

            let dropped = ctx.input(|i| i.raw.dropped_files.clone());
            if let Some(file) = dropped.first() {
                if let Some(path) = &file.path {
                    self.set_image(path.clone());
                }
            }
        }

        let is_win_iso = self
            .image_meta
            .as_ref()
            .map(|m| m.is_windows_udf_iso)
            .unwrap_or(false);

        egui::CentralPanel::default()
            .frame(egui::Frame::default().fill(BG_APP).inner_margin(16.0))
            .show(ctx, |ui| {
                // HEADER
                ui.horizontal(|ui| {
                    draw_brand_logo(ui);
                    ui.add_space(4.0);
                    ui.vertical(|ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("BootLite")
                                    .size(20.0)
                                    .strong()
                                    .color(TEXT_MAIN),
                            );
                            draw_pill(
                                ui,
                                "v0.6.9",
                                Color32::from_rgb(30, 58, 138),
                                ACCENT_GLOW,
                            );
                        });
                        ui.label(
                            RichText::new(
                                "Cross-Platform Raw USB Flasher, Windows 10/11 & AutoPilot Studio",
                            )
                            .size(11.5)
                            .color(TEXT_SUB),
                        );
                    });

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let about_btn = egui::Button::new(
                            RichText::new("About")
                                .size(11.5)
                                .strong()
                                .color(TEXT_MAIN),
                        )
                        .fill(Color32::from_rgb(30, 41, 59))
                        .stroke(Stroke::new(1.0_f32, BORDER_DIM))
                        .rounding(6.0);

                        if ui.add(about_btn).clicked() {
                            self.show_about_modal = true;
                        }
                        ui.add_space(6.0);

                        if self.has_root {
                            draw_pill(
                                ui,
                                "ADMIN UNLOCKED",
                                Color32::from_rgb(6, 78, 59),
                                ACCENT_SUCCESS,
                            );
                        } else {
                            let btn = egui::Button::new(
                                RichText::new("Unlock Admin Access")
                                    .size(12.0)
                                    .strong()
                                    .color(ACCENT_WARN),
                            )
                            .fill(Color32::from_rgb(69, 26, 3))
                            .stroke(Stroke::new(1.0_f32, Color32::from_rgb(146, 64, 14)))
                            .rounding(7.0);

                            let resp = ui.add(btn);
                            if resp.hovered() {
                                ctx.set_cursor_icon(CursorIcon::PointingHand);
                            }
                            if resp.clicked() {
                                if let Err(e) = relaunch_elevated(self.image_path.as_ref()) {
                                    *self.status.lock().unwrap() = JobStatus::Error(e.to_string());
                                }
                            }
                        }
                    });
                });

                ui.add_space(5.0);

                // 3-STAGE PIPELINE STEPPER BAR
                let step1_done = self.image_path.is_some();
                let step2_done = self.selected_drive_idx.is_some();
                let step3_done = matches!(current_status, JobStatus::Success { .. });

                egui::Frame::default()
                    .fill(Color32::from_rgb(15, 21, 36))
                    .stroke(Stroke::new(1.0_f32, BORDER_DIM))
                    .rounding(8.0)
                    .inner_margin(egui::Margin::symmetric(14.0, 5.0))
                    .show(ui, |ui| {
                        ui.columns(3, |cols| {
                            cols[0].horizontal(|ui| {
                                let c = if step1_done { ACCENT_SUCCESS } else { ACCENT_PRIMARY };
                                draw_pill(ui, "STEP 1", c.gamma_multiply(0.2), c);
                                ui.label(
                                    RichText::new(if step1_done { "Image Ready" } else { "Select Image" })
                                        .size(12.0)
                                        .strong()
                                        .color(if step1_done { TEXT_MAIN } else { TEXT_SUB }),
                                );
                            });
                            cols[1].horizontal(|ui| {
                                let c = if step2_done {
                                    ACCENT_SUCCESS
                                } else if step1_done {
                                    ACCENT_PRIMARY
                                } else {
                                    TEXT_DIM
                                };
                                draw_pill(ui, "STEP 2", c.gamma_multiply(0.2), c);
                                ui.label(
                                    RichText::new(if step2_done { "Drive Selected" } else { "Target Drive" })
                                        .size(12.0)
                                        .strong()
                                        .color(if step2_done { TEXT_MAIN } else { TEXT_SUB }),
                                );
                            });
                            cols[2].horizontal(|ui| {
                                let c = if step3_done {
                                    ACCENT_SUCCESS
                                } else if is_running {
                                    ACCENT_PRIMARY
                                } else {
                                    TEXT_DIM
                                };
                                draw_pill(ui, "STEP 3", c.gamma_multiply(0.2), c);
                                ui.label(
                                    RichText::new(if step3_done {
                                        "Verified"
                                    } else if is_running {
                                        "Flashing..."
                                    } else {
                                        "Flash & Verify"
                                    })
                                    .size(12.0)
                                    .strong()
                                    .color(if step3_done || is_running { TEXT_MAIN } else { TEXT_SUB }),
                                );
                            });
                        });
                    });

                ui.add_space(5.0);

                // STEP 1: RESPONSIVE IMAGE DROPZONE CARD (MULTI-ROW SO BADGES & BUTTONS NEVER COLLIDE)
                let has_img = self.image_path.is_some();
                let has_warn = self
                    .image_meta
                    .as_ref()
                    .and_then(|m| m.warning.as_ref())
                    .is_some();

                let card1_border = if is_hovering_file {
                    ACCENT_GLOW
                } else if has_warn {
                    ACCENT_WARN
                } else if has_img {
                    Color32::from_rgb(37, 99, 235)
                } else {
                    BORDER_DIM
                };
                let card1_fill = if is_hovering_file {
                    BG_SELECTED
                } else {
                    BG_CARD
                };

                egui::Frame::default()
                    .fill(card1_fill)
                    .stroke(Stroke::new(1.4_f32, card1_border))
                    .rounding(11.0)
                    .inner_margin(10.0)
                    .show(ui, |ui| {
                        // Row 1: Icon + Filename/Path (Left) and Browse/Change Button (Right)
                        ui.horizontal(|ui| {
                            draw_disc_icon(ui, has_img || is_hovering_file);
                            ui.add_space(4.0);

                            let text_col_w = (ui.available_width() - 125.0).max(200.0);
                            ui.allocate_ui_with_layout(
                                Vec2::new(text_col_w, 38.0),
                                egui::Layout::top_down(egui::Align::Min),
                                |ui| {
                                    if is_hovering_file {
                                        ui.label(
                                            RichText::new("Release Mouse to Load Bootable Disk Image")
                                                .size(13.5)
                                                .strong()
                                                .color(ACCENT_GLOW),
                                        );
                                        ui.label(
                                            RichText::new("Supports .iso, .img, .dmg, .gz, .bz2, .xz, and .zst")
                                                .size(11.5)
                                                .color(TEXT_MAIN),
                                        );
                                    } else {
                                        match &self.image_path {
                                            Some(p) => {
                                                let name = p
                                                    .file_name()
                                                    .map(|n| n.to_string_lossy().to_string())
                                                    .unwrap_or_else(|| p.display().to_string());
                                                ui.label(
                                                    RichText::new(truncate_middle(&name, 52))
                                                        .size(13.5)
                                                        .strong()
                                                        .color(TEXT_MAIN),
                                                );
                                                if let Some(warn) = self
                                                    .image_meta
                                                    .as_ref()
                                                    .and_then(|m| m.warning.as_ref())
                                                {
                                                    ui.label(
                                                        RichText::new(truncate_middle(warn, 74))
                                                            .size(11.0)
                                                            .color(ACCENT_WARN),
                                                    );
                                                } else {
                                                    let full_p = p.display().to_string();
                                                    ui.label(
                                                        RichText::new(truncate_middle(&full_p, 68))
                                                            .size(11.0)
                                                            .color(TEXT_SUB),
                                                    );
                                                }
                                            }
                                            None => {
                                                ui.label(
                                                    RichText::new("Select Bootable OS Image")
                                                        .size(14.0)
                                                        .strong()
                                                        .color(TEXT_MAIN),
                                                );
                                                ui.horizontal_wrapped(|ui| {
                                                    ui.label(
                                                        RichText::new("Drag & drop or browse")
                                                            .size(11.5)
                                                            .color(TEXT_SUB),
                                                    );
                                                    for ext in ["ISO", "IMG", "DMG", "GZ", "BZ2", "XZ", "ZST"] {
                                                        draw_pill(
                                                            ui,
                                                            ext,
                                                            Color32::from_rgb(30, 41, 59),
                                                            TEXT_SUB,
                                                        );
                                                    }
                                                });
                                            }
                                        }
                                    }
                                },
                            );

                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.add_enabled_ui(!is_running, |ui| {
                                    let label = if has_img { "Change File" } else { "Browse File..." };
                                    let btn_fill = if has_img {
                                        Color32::from_rgb(30, 41, 59)
                                    } else {
                                        ACCENT_PRIMARY
                                    };
                                    let btn = egui::Button::new(
                                        RichText::new(label)
                                            .size(12.5)
                                            .strong()
                                            .color(Color32::WHITE),
                                    )
                                    .fill(btn_fill)
                                    .rounding(8.0)
                                    .min_size(Vec2::new(110.0, 34.0));

                                    let resp = ui.add(btn);
                                    if resp.hovered() {
                                        ctx.set_cursor_icon(CursorIcon::PointingHand);
                                    }
                                    if resp.clicked() {
                                        self.browse_image();
                                    }
                                });
                            });
                        });

                        if has_img {
                            // Row 2: Wrapped Image Metadata Pills (Never collides with Change File button)
                            ui.add_space(4.0);
                            ui.horizontal_wrapped(|ui| {
                                draw_pill(
                                    ui,
                                    &format_bytes(self.image_size),
                                    Color32::from_rgb(30, 58, 138),
                                    ACCENT_GLOW,
                                );
                                if let Some(meta) = &self.image_meta {
                                    let (bg, fg) = if meta.warning.is_some() {
                                        (Color32::from_rgb(69, 26, 3), ACCENT_WARN)
                                    } else {
                                        (Color32::from_rgb(6, 78, 59), ACCENT_SUCCESS)
                                    };
                                    draw_pill(ui, &meta.scheme, bg, fg);
                                    draw_pill(
                                        ui,
                                        meta.compression,
                                        Color32::from_rgb(30, 41, 59),
                                        TEXT_SUB,
                                    );
                                }
                                if is_win_iso && self.unattend_config.extract_autopilot_hash {
                                    draw_pill(
                                        ui,
                                        "AutoPilot Hash -> USB \\AutoPilot\\",
                                        Color32::from_rgb(6, 78, 59),
                                        ACCENT_SUCCESS,
                                    );
                                }
                            });

                            // Row 3: Expected SHA-256 Checksum Bar (Responsive width)
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("Expected SHA-256:")
                                        .size(11.0)
                                        .color(TEXT_SUB),
                                );
                                let input_w = (ui.available_width() - 150.0).max(160.0);
                                let edit = egui::TextEdit::singleline(&mut self.expected_sha256)
                                    .hint_text("Optional: paste official SHA-256 checksum to verify...")
                                    .desired_width(input_w)
                                    .font(egui::TextStyle::Monospace);
                                ui.add_enabled(!is_running, edit);

                                ui.add_enabled_ui(!is_running, |ui| {
                                    if small_slate_button(ui, "Check Hash").clicked() {
                                        self.start_file_hash_check();
                                    }
                                    if !self.expected_sha256.is_empty()
                                        && small_slate_button(ui, "Clear").clicked()
                                    {
                                        self.expected_sha256.clear();
                                    }
                                });
                            });

                            // Row 4 (Windows 10/11 ISO Only): Direct-to-Format Pre-Flash Controls & AutoPilot Bar
                            if is_win_iso {
                                ui.add_space(4.0);
                                egui::Frame::default()
                                    .fill(Color32::from_rgb(15, 23, 42))
                                    .stroke(Stroke::new(1.0_f32, Color32::from_rgb(37, 99, 235)))
                                    .rounding(7.0)
                                    .inner_margin(egui::Margin::symmetric(9.0, 6.0))
                                    .show(ui, |ui| {
                                        ui.horizontal_wrapped(|ui| {
                                            ui.add_enabled_ui(!is_running, |ui| {
                                                ui.checkbox(
                                                    &mut self.unattend_config.enabled,
                                                    RichText::new("Jump Straight to Disk Format")
                                                        .size(11.5)
                                                        .strong()
                                                        .color(TEXT_MAIN),
                                                );
                                                ui.add_space(4.0);
                                                ui.checkbox(
                                                    &mut self.unattend_config.extract_autopilot_hash,
                                                    RichText::new("Save AutoPilot CSV (\\AutoPilot\\)")
                                                        .size(11.5)
                                                        .strong()
                                                        .color(TEXT_MAIN),
                                                );
                                            });

                                            ui.with_layout(
                                                egui::Layout::right_to_left(egui::Align::Center),
                                                |ui| {
                                                    ui.add_enabled_ui(!is_running, |ui| {
                                                        let active_cnt = self
                                                            .unattend_config
                                                            .active_tweak_count();
                                                        let btn_lbl = format!(
                                                            "More Setup Options ({})",
                                                            active_cnt
                                                        );
                                                        let ubtn = egui::Button::new(
                                                            RichText::new(btn_lbl)
                                                                .size(11.0)
                                                                .strong()
                                                                .color(Color32::WHITE),
                                                        )
                                                        .fill(ACCENT_PRIMARY)
                                                        .rounding(6.0);

                                                        let resp = ui.add(ubtn);
                                                        if resp.hovered() {
                                                            ctx.set_cursor_icon(
                                                                CursorIcon::PointingHand,
                                                            );
                                                        }
                                                        if resp.clicked() {
                                                            self.show_unattend_modal = true;
                                                        }
                                                    });
                                                },
                                            );
                                        });

                                        if self.unattend_config.enabled {
                                            ui.add_space(3.0);
                                            ui.horizontal_wrapped(|ui| {
                                                ui.add_enabled_ui(!is_running, |ui| {
                                                    ui.label(
                                                        RichText::new("Edition to Install:")
                                                            .size(11.0)
                                                            .color(TEXT_SUB),
                                                    );
                                                    for ed in [
                                                        WindowsEdition::Pro,
                                                        WindowsEdition::Home,
                                                        WindowsEdition::HomeSingleLanguage,
                                                        WindowsEdition::Enterprise,
                                                        WindowsEdition::PromptUser,
                                                    ] {
                                                        let active =
                                                            self.unattend_config.edition == ed;
                                                        let b = egui::Button::new(
                                                            RichText::new(ed.short_label())
                                                                .size(10.5)
                                                                .strong()
                                                                .color(if active {
                                                                    Color32::WHITE
                                                                } else {
                                                                    TEXT_SUB
                                                                }),
                                                        )
                                                        .fill(if active {
                                                            ACCENT_PRIMARY
                                                        } else {
                                                            Color32::from_rgb(30, 41, 59)
                                                        })
                                                        .rounding(5.0);
                                                        if ui.add(b).clicked() {
                                                            self.unattend_config.edition = ed;
                                                        }
                                                    }
                                                });
                                            });
                                        }
                                    });
                            }
                        }
                    });

                ui.add_space(5.0);

                // STEP 2: TARGET USB DRIVE SELECTOR CARD
                let is_compressed = self
                    .image_meta
                    .as_ref()
                    .map(|m| m.is_compressed)
                    .unwrap_or(false);
                let required_bytes = if is_win_iso {
                    self.image_size + WIN_ISO_OVERHEAD_BYTES
                } else {
                    self.image_size
                };

                egui::Frame::default()
                    .fill(BG_CARD)
                    .stroke(Stroke::new(1.2_f32, BORDER_DIM))
                    .rounding(11.0)
                    .inner_margin(10.0)
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("TARGET DESTINATION DRIVE (AUTO-HOTPLUG)")
                                    .size(11.0)
                                    .strong()
                                    .color(TEXT_SUB),
                            );
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.add_enabled_ui(!is_running, |ui| {
                                    if small_slate_button(ui, "Rescan").clicked() {
                                        self.refresh_drives(true);
                                    }

                                    if self.selected_drive_idx.is_some() && !self.drives.is_empty() {
                                        let reset_btn = egui::Button::new(
                                            RichText::new("Reset / Format USB")
                                                .size(11.0)
                                                .strong()
                                                .color(ACCENT_GLOW),
                                        )
                                        .fill(Color32::from_rgb(23, 37, 84))
                                        .stroke(Stroke::new(1.0_f32, ACCENT_PRIMARY))
                                        .rounding(6.0);

                                        if ui.add(reset_btn).clicked() {
                                            if !self.has_root {
                                                if let Err(e) =
                                                    relaunch_elevated(self.image_path.as_ref())
                                                {
                                                    *self.status.lock().unwrap() =
                                                        JobStatus::Error(e.to_string());
                                                }
                                            } else {
                                                self.show_reset_modal = true;
                                            }
                                        }
                                    }

                                    ui.add_space(4.0);
                                    if draw_toggle_switch(ui, &mut self.allow_virtual).changed() {
                                        self.refresh_drives(true);
                                    }
                                    ui.label(
                                        RichText::new("Virtual Disks")
                                            .size(11.0)
                                            .color(TEXT_SUB),
                                    );
                                });
                            });
                        });

                        ui.add_space(4.0);

                        if self.drives.is_empty() {
                            egui::Frame::default()
                                .fill(BG_APP)
                                .stroke(Stroke::new(1.0_f32, BORDER_DIM))
                                .rounding(9.0)
                                .inner_margin(9.0)
                                .show(ui, |ui| {
                                    ui.vertical_centered(|ui| {
                                        ui.label(
                                            RichText::new("No External USB / SD Drive Connected")
                                                .size(13.0)
                                                .strong()
                                                .color(TEXT_MAIN),
                                        );
                                        ui.label(
                                            RichText::new(
                                                "Plug in a USB flash drive or SD card — BootLite will detect it automatically.",
                                            )
                                            .size(11.5)
                                            .color(TEXT_SUB),
                                        );
                                    });
                                });
                        } else {
                            egui::ScrollArea::vertical()
                                .id_salt("drives_scroll")
                                .max_height(88.0)
                                .show(ui, |ui| {
                                    for (idx, d) in self.drives.iter().enumerate() {
                                        let is_selected = self.selected_drive_idx == Some(idx);
                                        let too_small = has_img
                                            && !is_compressed
                                            && required_bytes > d.size_bytes;
                                        let source_on_target = self
                                            .drive_has_source
                                            .get(idx)
                                            .copied()
                                            .unwrap_or(false);

                                        let fill = if is_selected { BG_SELECTED } else { BG_APP };
                                        let border = if too_small || source_on_target {
                                            ACCENT_DANGER
                                        } else if is_selected {
                                            ACCENT_PRIMARY
                                        } else {
                                            BORDER_DIM
                                        };

                                        let resp = egui::Frame::default()
                                            .fill(fill)
                                            .stroke(Stroke::new(1.5_f32, border))
                                            .rounding(9.0)
                                            .inner_margin(8.0)
                                            .show(ui, |ui| {
                                                ui.horizontal(|ui| {
                                                    draw_usb_icon(ui, is_selected);
                                                    ui.add_space(6.0);
                                                    ui.vertical(|ui| {
                                                        ui.horizontal_wrapped(|ui| {
                                                            ui.label(
                                                                RichText::new(&d.model)
                                                                    .size(13.0)
                                                                    .strong()
                                                                    .color(TEXT_MAIN),
                                                            );
                                                            draw_pill(
                                                                ui,
                                                                &d.bus,
                                                                Color32::from_rgb(30, 41, 59),
                                                                TEXT_SUB,
                                                            );
                                                            if too_small {
                                                                draw_pill(
                                                                    ui,
                                                                    "TOO SMALL",
                                                                    Color32::from_rgb(127, 29, 29),
                                                                    Color32::from_rgb(252, 165, 165),
                                                                );
                                                            }
                                                            if source_on_target {
                                                                draw_pill(
                                                                    ui,
                                                                    "CONTAINS SOURCE ISO",
                                                                    Color32::from_rgb(127, 29, 29),
                                                                    Color32::from_rgb(252, 165, 165),
                                                                );
                                                            }
                                                        });
                                                        ui.label(
                                                            RichText::new(format!(
                                                                "Device: {} ({})",
                                                                d.id,
                                                                d.raw_device_path.display()
                                                            ))
                                                            .size(11.0)
                                                            .color(TEXT_SUB),
                                                        );
                                                    });

                                                    ui.with_layout(
                                                        egui::Layout::right_to_left(egui::Align::Center),
                                                        |ui| {
                                                            draw_pill(
                                                                ui,
                                                                &format_bytes(d.size_bytes),
                                                                Color32::from_rgb(6, 78, 59),
                                                                ACCENT_SUCCESS,
                                                            );
                                                        },
                                                    );
                                                });
                                            })
                                            .response;

                                        let click_resp = resp.interact(Sense::click());
                                        if click_resp.hovered() && !is_running {
                                            ctx.set_cursor_icon(CursorIcon::PointingHand);
                                        }
                                        if click_resp.clicked() && !is_running {
                                            self.selected_drive_idx = Some(idx);
                                            push_log(
                                                &self.logs,
                                                format!(
                                                    "Selected target device: {} ({}) -> {}",
                                                    d.model,
                                                    d.id,
                                                    d.raw_device_path.display()
                                                ),
                                            );
                                        }
                                        ui.add_space(4.0);
                                    }
                                });
                        }
                    });

                ui.add_space(5.0);

                // STEP 3: FLASH OPTIONS & EXECUTION CARD
                let selected_too_small = self
                    .selected_drive_idx
                    .and_then(|idx| self.drives.get(idx))
                    .map(|d| has_img && !is_compressed && required_bytes > d.size_bytes)
                    .unwrap_or(false);
                let selected_has_source = self
                    .selected_drive_idx
                    .and_then(|idx| self.drive_has_source.get(idx).copied())
                    .unwrap_or(false);
                let selected_drive_valid = self
                    .selected_drive_idx
                    .and_then(|idx| self.drives.get(idx))
                    .map(|_| !selected_too_small && !selected_has_source)
                    .unwrap_or(false);

                let can_flash = !is_running
                    && self.image_path.is_some()
                    && selected_drive_valid
                    && !self.drives.is_empty();

                match current_status {
                    JobStatus::Idle => {
                        egui::Frame::default()
                            .fill(BG_CARD)
                            .stroke(Stroke::new(1.2_f32, BORDER_DIM))
                            .rounding(11.0)
                            .inner_margin(10.0)
                            .show(ui, |ui| {
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        RichText::new("Scheme:")
                                            .size(11.5)
                                            .strong()
                                            .color(TEXT_SUB),
                                    );
                                    for (s, lbl) in [
                                        (PartitionScheme::Auto, "Auto"),
                                        (PartitionScheme::Gpt, "GPT"),
                                        (PartitionScheme::Mbr, "MBR"),
                                    ] {
                                        let active = self.partition_scheme == s;
                                        let btn = egui::Button::new(
                                            RichText::new(lbl)
                                                .size(11.0)
                                                .strong()
                                                .color(if active {
                                                    Color32::WHITE
                                                } else {
                                                    TEXT_SUB
                                                }),
                                        )
                                        .fill(if active {
                                            ACCENT_PRIMARY
                                        } else {
                                            Color32::from_rgb(30, 41, 59)
                                        })
                                        .rounding(5.0);
                                        let resp = ui.add(btn);
                                        if resp.hovered() {
                                            ctx.set_cursor_icon(CursorIcon::PointingHand);
                                        }
                                        if resp.clicked() {
                                            self.partition_scheme = s;
                                        }
                                    }

                                    ui.add_space(6.0);
                                    ui.separator();
                                    ui.add_space(4.0);

                                    ui.label(
                                        RichText::new("Verify:")
                                            .size(11.5)
                                            .strong()
                                            .color(TEXT_SUB),
                                    );
                                    for (vm, vlbl) in [
                                        (VerifyMode::Fast, "Fast (~3s)"),
                                        (VerifyMode::Full, "Full (100%)"),
                                        (VerifyMode::None, "Off"),
                                    ] {
                                        let active = self.verify_mode == vm;
                                        let btn = egui::Button::new(
                                            RichText::new(vlbl)
                                                .size(11.0)
                                                .strong()
                                                .color(if active {
                                                    Color32::WHITE
                                                } else {
                                                    TEXT_SUB
                                                }),
                                        )
                                        .fill(if active {
                                            ACCENT_SUCCESS
                                        } else {
                                            Color32::from_rgb(30, 41, 59)
                                        })
                                        .rounding(5.0);
                                        let resp = ui.add(btn);
                                        if resp.hovered() {
                                            ctx.set_cursor_icon(CursorIcon::PointingHand);
                                        }
                                        if resp.clicked() {
                                            self.verify_mode = vm;
                                        }
                                    }

                                    ui.add_space(6.0);
                                    ui.separator();
                                    ui.add_space(4.0);

                                    ui.label(
                                        RichText::new("Auto-Eject:")
                                            .size(11.5)
                                            .color(TEXT_SUB),
                                    );
                                    draw_toggle_switch(ui, &mut self.auto_eject);
                                });

                                ui.add_space(6.0);

                                ui.add_enabled_ui(can_flash, |ui| {
                                    let fill = if can_flash {
                                        ACCENT_PRIMARY
                                    } else {
                                        Color32::from_rgb(26, 35, 52)
                                    };
                                    let btn_text = if can_flash {
                                        "Flash & Verify Drive"
                                    } else if !has_img {
                                        "Select an OS Image & Target USB Drive to Flash"
                                    } else if selected_has_source {
                                        "Cannot Flash: Source Image Resides on Target Drive"
                                    } else if selected_too_small {
                                        "Selected Target Drive Is Too Small for Image"
                                    } else {
                                        "Connect & Select a Target USB Drive to Flash"
                                    };
                                    let btn = egui::Button::new(
                                        RichText::new(btn_text)
                                            .size(13.5)
                                            .strong()
                                            .color(if can_flash {
                                                Color32::WHITE
                                            } else {
                                                TEXT_DIM
                                            }),
                                    )
                                    .fill(fill)
                                    .stroke(Stroke::new(
                                        1.0_f32,
                                        if can_flash { ACCENT_GLOW } else { BORDER_DIM },
                                    ))
                                    .rounding(8.0)
                                    .min_size(Vec2::new(ui.available_width(), 36.0));

                                    let resp = ui.add(btn);
                                    if resp.hovered() && can_flash {
                                        ctx.set_cursor_icon(CursorIcon::PointingHand);
                                    }
                                    if resp.clicked() {
                                        if !self.has_root {
                                            if let Err(e) =
                                                relaunch_elevated(self.image_path.as_ref())
                                            {
                                                *self.status.lock().unwrap() =
                                                    JobStatus::Error(e.to_string());
                                            }
                                        } else {
                                            self.show_confirm_modal = true;
                                        }
                                    }
                                });
                            });
                    }
                    JobStatus::Running {
                        phase,
                        progress,
                        speed_mbps,
                        bytes_done,
                        total_bytes,
                        elapsed_secs,
                        eta_secs,
                    } => {
                        egui::Frame::default()
                            .fill(BG_CARD)
                            .stroke(Stroke::new(1.2_f32, ACCENT_PRIMARY))
                            .rounding(10.0)
                            .inner_margin(11.0)
                            .show(ui, |ui| {
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        RichText::new(&phase).size(12.5).strong().color(TEXT_MAIN),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ui
                                                .add(
                                                    egui::Button::new(
                                                        RichText::new("Abort")
                                                            .size(11.5)
                                                            .strong()
                                                            .color(Color32::WHITE),
                                                    )
                                                    .fill(ACCENT_DANGER)
                                                    .rounding(6.0),
                                                )
                                                .clicked()
                                            {
                                                push_log(
                                                    &self.logs,
                                                    "[WARN] User requested abort — stopping I/O stream...",
                                                );
                                                self.cancel_flag.store(true, Ordering::Relaxed);
                                            }
                                            let eta_label = match eta_secs {
                                                Some(s) => format!("ETA {}", format_duration(s)),
                                                None => "ETA calculating...".to_string(),
                                            };
                                            draw_pill(
                                                ui,
                                                &eta_label,
                                                Color32::from_rgb(30, 41, 59),
                                                ACCENT_WARN,
                                            );
                                            draw_pill(
                                                ui,
                                                &format!("Elapsed {}", format_duration(elapsed_secs)),
                                                Color32::from_rgb(30, 41, 59),
                                                TEXT_SUB,
                                            );
                                            draw_pill(
                                                ui,
                                                &format!("{:.1} MB/s", speed_mbps),
                                                Color32::from_rgb(30, 58, 138),
                                                ACCENT_GLOW,
                                            );
                                        },
                                    );
                                });
                                ui.add_space(5.0);
                                let msg = format!(
                                    "{:.1}%  •  {} / {}",
                                    progress * 100.0,
                                    format_bytes(bytes_done),
                                    format_bytes(total_bytes)
                                );
                                ui.add(
                                    egui::ProgressBar::new(progress)
                                        .text(msg)
                                        .fill(ACCENT_PRIMARY)
                                        .animate(true),
                                );
                            });
                    }
                    JobStatus::Success {
                        hash,
                        elapsed_secs,
                        ejected,
                    } => {
                        egui::Frame::default()
                            .fill(Color32::from_rgb(6, 46, 34))
                            .stroke(Stroke::new(1.2_f32, ACCENT_SUCCESS))
                            .rounding(10.0)
                            .inner_margin(11.0)
                            .show(ui, |ui| {
                                ui.horizontal_wrapped(|ui| {
                                    draw_pill(
                                        ui,
                                        "VERIFIED",
                                        Color32::from_rgb(6, 78, 59),
                                        ACCENT_SUCCESS,
                                    );
                                    let suffix = if ejected { " — Safely Ejected" } else { "" };
                                    ui.label(
                                        RichText::new(format!(
                                            "Flash & Verification Complete ({}){}",
                                            format_duration(elapsed_secs),
                                            suffix
                                        ))
                                        .size(12.5)
                                        .strong()
                                        .color(ACCENT_SUCCESS),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if small_slate_button(ui, "Flash Another").clicked() {
                                                *self.status.lock().unwrap() = JobStatus::Idle;
                                            }
                                            if small_slate_button(ui, "Copy SHA-256").clicked() {
                                                ctx.copy_text(hash.clone());
                                            }
                                        },
                                    );
                                });
                                ui.add_space(3.0);
                                ui.monospace(
                                    RichText::new(format!("SHA-256: {}", hash))
                                        .size(11.0)
                                        .color(TEXT_MAIN),
                                );
                            });
                    }
                    JobStatus::ResetSuccess {
                        drive_name,
                        elapsed_secs,
                    } => {
                        egui::Frame::default()
                            .fill(Color32::from_rgb(6, 46, 34))
                            .stroke(Stroke::new(1.2_f32, ACCENT_SUCCESS))
                            .rounding(10.0)
                            .inner_margin(11.0)
                            .show(ui, |ui| {
                                ui.horizontal_wrapped(|ui| {
                                    draw_pill(
                                        ui,
                                        "RESTORED",
                                        Color32::from_rgb(6, 78, 59),
                                        ACCENT_SUCCESS,
                                    );
                                    ui.label(
                                        RichText::new(format!(
                                            "{} formatted as full-capacity ExFAT ({})",
                                            drive_name,
                                            format_duration(elapsed_secs)
                                        ))
                                        .size(12.5)
                                        .strong()
                                        .color(ACCENT_SUCCESS),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if small_slate_button(ui, "Done").clicked() {
                                                *self.status.lock().unwrap() = JobStatus::Idle;
                                            }
                                        },
                                    );
                                });
                            });
                    }
                    JobStatus::Error(err) => {
                        egui::Frame::default()
                            .fill(Color32::from_rgb(55, 12, 12))
                            .stroke(Stroke::new(1.2_f32, ACCENT_DANGER))
                            .rounding(10.0)
                            .inner_margin(11.0)
                            .show(ui, |ui| {
                                ui.horizontal_wrapped(|ui| {
                                    draw_pill(
                                        ui,
                                        "FAILED",
                                        Color32::from_rgb(127, 29, 29),
                                        Color32::from_rgb(252, 165, 165),
                                    );
                                    ui.label(
                                        RichText::new(&err)
                                            .size(11.5)
                                            .color(Color32::from_rgb(252, 165, 165)),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if small_slate_button(ui, "Dismiss").clicked() {
                                                *self.status.lock().unwrap() = JobStatus::Idle;
                                            }
                                        },
                                    );
                                });
                            });
                    }
                }

                ui.add_space(5.0);

                // LIVE HARDWARE & VERIFICATION LOG CONSOLE
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("LIVE HARDWARE & VERIFICATION LOG")
                            .size(10.5)
                            .strong()
                            .color(TEXT_SUB),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let toggle_text = if self.show_log_drawer {
                            "Hide Log"
                        } else {
                            "Show Log"
                        };
                        if small_slate_button(ui, toggle_text).clicked() {
                            self.show_log_drawer = !self.show_log_drawer;
                        }
                        if small_slate_button(ui, "Clear").clicked() {
                            self.logs.lock().unwrap().clear();
                        }
                        if small_slate_button(ui, "Copy Log").clicked() {
                            let full_log = self.logs.lock().unwrap().join("\n");
                            ctx.copy_text(full_log);
                        }
                    });
                });

                if self.show_log_drawer {
                    let remaining_h = (ui.available_height() - 4.0).max(95.0);
                    egui::Frame::default()
                        .fill(BG_TERMINAL)
                        .stroke(Stroke::new(1.0_f32, BORDER_DIM))
                        .rounding(8.0)
                        .inner_margin(10.0)
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            egui::ScrollArea::both()
                                .id_salt("hardware_log_console")
                                .auto_shrink([false, false])
                                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
                                .max_height(remaining_h)
                                .min_scrolled_height(remaining_h)
                                .stick_to_bottom(true)
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    let entries = self.logs.lock().unwrap().clone();
                                    for line in entries {
                                        let color = if line.contains("[OK]") {
                                            ACCENT_SUCCESS
                                        } else if line.contains("[ERROR]") {
                                            ACCENT_DANGER
                                        } else if line.contains("[WARN]") {
                                            ACCENT_WARN
                                        } else if line.contains("STARTING FLASH JOB")
                                            || line.contains("Stream SHA-256")
                                            || line.contains("RESETTING & FORMATTING")
                                            || line.contains("AutoPilot")
                                        {
                                            ACCENT_GLOW
                                        } else {
                                            Color32::from_rgb(165, 180, 202)
                                        };
                                        ui.label(
                                            RichText::new(line)
                                                .size(11.0)
                                                .monospace()
                                                .color(color),
                                        );
                                    }
                                });
                        });
                }
            });

        // WINDOWS 10/11 UNATTENDED & AUTOPILOT SETUP STUDIO MODAL
        if self.show_unattend_modal {
            egui::Window::new("Windows 10/11 Setup & AutoPilot Studio")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.set_min_width(560.0);
                    ui.set_max_width(560.0);

                    egui::Frame::default()
                        .fill(Color32::from_rgb(15, 21, 36))
                        .stroke(Stroke::new(1.0_f32, BORDER_DIM))
                        .rounding(8.0)
                        .inner_margin(10.0)
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                draw_toggle_switch(
                                    ui,
                                    &mut self.unattend_config.extract_autopilot_hash,
                                );
                                ui.label(
                                    RichText::new(
                                        "Extract Laptop AutoPilot Hardware Hash to USB (\\AutoPilot\\)",
                                    )
                                    .size(12.5)
                                    .strong()
                                    .color(if self.unattend_config.extract_autopilot_hash {
                                        ACCENT_SUCCESS
                                    } else {
                                        TEXT_MAIN
                                    }),
                                );
                            });
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                draw_toggle_switch(ui, &mut self.unattend_config.enabled);
                                ui.label(
                                    RichText::new(
                                        "Enable Unattended Windows Setup Tweaks (autounattend.xml)",
                                    )
                                    .size(12.5)
                                    .strong()
                                    .color(if self.unattend_config.enabled {
                                        ACCENT_GLOW
                                    } else {
                                        TEXT_SUB
                                    }),
                                );
                            });
                        });

                    ui.add_space(6.0);

                    // Studio Tabs
                    ui.horizontal_wrapped(|ui| {
                        for (tab, label) in [
                            (UnattendTab::Basic, "Basic Setup"),
                            (UnattendTab::Advanced, "Advanced & De-Bloat"),
                            (UnattendTab::AutoPilot, "AutoPilot Hash Script"),
                            (UnattendTab::XmlPreview, "Live XML Preview"),
                        ] {
                            let active = self.unattend_tab == tab;
                            let btn = egui::Button::new(
                                RichText::new(label)
                                    .size(11.5)
                                    .strong()
                                    .color(if active { Color32::WHITE } else { TEXT_SUB }),
                            )
                            .fill(if active {
                                ACCENT_PRIMARY
                            } else {
                                Color32::from_rgb(30, 41, 59)
                            })
                            .rounding(6.0);
                            if ui.add(btn).clicked() {
                                self.unattend_tab = tab;
                            }
                        }
                    });

                    ui.separator();

                    match self.unattend_tab {
                        UnattendTab::Basic => {
                            ui.add_enabled_ui(self.unattend_config.enabled, |ui| {
                                ui.checkbox(
                                    &mut self.unattend_config.bypass_hardware_checks,
                                    "Remove requirement for 4GB+ RAM, Secure Boot, and TPM 2.0",
                                );
                                ui.checkbox(
                                    &mut self.unattend_config.bypass_ms_account,
                                    "Remove requirement for an online Microsoft Account (OOBE\\BYPASSNRO)",
                                );
                                ui.checkbox(
                                    &mut self.unattend_config.disable_privacy_questions,
                                    "Disable all OOBE data collection / telemetry privacy questions",
                                );
                                ui.checkbox(
                                    &mut self.unattend_config.disable_bitlocker,
                                    "Disable automatic BitLocker device encryption on first boot",
                                );
                                ui.add_space(4.0);
                                ui.checkbox(
                                    &mut self.unattend_config.create_local_account,
                                    "Create a pre-configured Local Administrator Account:",
                                );
                                if self.unattend_config.create_local_account {
                                    ui.indent("local_acct_indent", |ui| {
                                        ui.horizontal(|ui| {
                                            ui.label("Username:");
                                            ui.add(
                                                egui::TextEdit::singleline(
                                                    &mut self.unattend_config.local_username,
                                                )
                                                .desired_width(135.0),
                                            );
                                            ui.label("Password (optional):");
                                            ui.add(
                                                egui::TextEdit::singleline(
                                                    &mut self.unattend_config.local_password,
                                                )
                                                .password(true)
                                                .desired_width(135.0),
                                            );
                                        });
                                        ui.checkbox(
                                            &mut self.unattend_config.auto_logon,
                                            "Automatically log into this account on first boot",
                                        );
                                    });
                                }
                            });
                        }
                        UnattendTab::Advanced => {
                            ui.add_enabled_ui(self.unattend_config.enabled, |ui| {
                                ui.horizontal(|ui| {
                                    ui.label("Custom PC Hostname (optional):");
                                    ui.add(
                                        egui::TextEdit::singleline(
                                            &mut self.unattend_config.computer_name,
                                        )
                                        .hint_text("e.g. WORKSTATION-01")
                                        .desired_width(180.0),
                                    );
                                });
                                ui.horizontal_wrapped(|ui| {
                                    ui.label("ISO Language:");
                                    ui.add(
                                        egui::TextEdit::singleline(
                                            &mut self.unattend_config.ui_language,
                                        )
                                        .hint_text("en-US")
                                        .desired_width(75.0),
                                    );
                                    ui.label("Time/Currency:");
                                    ui.add(
                                        egui::TextEdit::singleline(
                                            &mut self.unattend_config.time_currency_locale,
                                        )
                                        .hint_text("en-IN")
                                        .desired_width(75.0),
                                    );
                                    ui.label("Keyboard:");
                                    ui.add(
                                        egui::TextEdit::singleline(
                                            &mut self.unattend_config.keyboard_locale,
                                        )
                                        .hint_text("en-US")
                                        .desired_width(75.0),
                                    );
                                });
                                ui.add_space(4.0);
                                ui.checkbox(
                                    &mut self.unattend_config.remove_bloatware_widgets,
                                    "Disable Windows 11 Widgets, Consumer Features & Start Menu Bing Search",
                                );
                                ui.checkbox(
                                    &mut self.unattend_config.classic_context_menu_and_ext,
                                    "Restore classic Windows 10 right-click menu & show file extensions",
                                );
                                ui.add_space(4.0);
                                ui.label("Custom First-Logon Command (CMD / PowerShell):");
                                ui.add(
                                    egui::TextEdit::singleline(
                                        &mut self.unattend_config.custom_firstlogon_cmd,
                                    )
                                    .hint_text(
                                        "Optional command to execute on first desktop login...",
                                    )
                                    .desired_width(520.0)
                                    .font(egui::TextStyle::Monospace),
                                );
                            });
                        }
                        UnattendTab::AutoPilot => {
                            ui.label(
                                RichText::new(
                                    "How USB AutoPilot Hardware Hash Extraction Works:",
                                )
                                .size(12.5)
                                .strong()
                                .color(TEXT_MAIN),
                            );
                            ui.label(
                                RichText::new(
                                    "• BootLite creates an 'AutoPilot' folder on the USB drive containing Extract-AutoPilotHash.ps1 and Extract-AutoPilotHash.cmd.\n\
                                     • During Windows installation (or when you run Extract-AutoPilotHash.cmd on any laptop), it queries WMI MDM_DevDetail_Ext01 offline and writes a single Intune-ready CSV:\n\
                                       \\AutoPilot\\AutoPilotHWID_<SerialNumber>.csv",
                                )
                                .size(11.0)
                                .color(TEXT_SUB),
                            );
                            ui.add_space(4.0);
                            let ps1_str =
                                bootlite_core::unattend::generate_autopilot_ps1_script();
                            egui::Frame::default()
                                .fill(BG_TERMINAL)
                                .stroke(Stroke::new(1.0_f32, BORDER_DIM))
                                .rounding(6.0)
                                .inner_margin(8.0)
                                .show(ui, |ui| {
                                    egui::ScrollArea::vertical()
                                        .id_salt("autopilot_ps1_scroll")
                                        .max_height(140.0)
                                        .show(ui, |ui| {
                                            ui.monospace(
                                                RichText::new(ps1_str)
                                                    .size(10.0)
                                                    .color(ACCENT_SUCCESS),
                                            );
                                        });
                                });
                        }
                        UnattendTab::XmlPreview => {
                            let xml_str = self.unattend_config.generate_xml();
                            egui::Frame::default()
                                .fill(BG_TERMINAL)
                                .stroke(Stroke::new(1.0_f32, BORDER_DIM))
                                .rounding(6.0)
                                .inner_margin(8.0)
                                .show(ui, |ui| {
                                    egui::ScrollArea::both()
                                        .id_salt("unattend_xml_scroll")
                                        .max_height(185.0)
                                        .show(ui, |ui| {
                                            ui.monospace(
                                                RichText::new(&xml_str)
                                                    .size(10.5)
                                                    .color(ACCENT_GLOW),
                                            );
                                        });
                                });
                            ui.horizontal(|ui| {
                                if small_slate_button(ui, "Copy XML to Clipboard").clicked() {
                                    ctx.copy_text(xml_str.clone());
                                }
                                if small_slate_button(ui, "Save autounattend.xml...").clicked() {
                                    if let Some(save_path) = rfd::FileDialog::new()
                                        .set_file_name("autounattend.xml")
                                        .save_file()
                                    {
                                        let _ = fs::write(save_path, xml_str.as_bytes());
                                    }
                                }
                            });
                        }
                    }

                    ui.add_space(8.0);
                    ui.separator();
                    ui.horizontal(|ui| {
                        let save_btn = egui::Button::new(
                            RichText::new("Apply & Close")
                                .strong()
                                .color(Color32::WHITE),
                        )
                        .fill(ACCENT_PRIMARY)
                        .rounding(7.0);
                        if ui.add(save_btn).clicked() {
                            self.show_unattend_modal = false;
                        }
                        if small_slate_button(ui, "Reset Defaults").clicked() {
                            let was_enabled = self.unattend_config.enabled;
                            self.unattend_config = WindowsUnattendConfig::default();
                            self.unattend_config.enabled = was_enabled;
                        }
                    });
                });
        }

        // SAFETY CONFIRMATION MODAL (FLASH)
        if self.show_confirm_modal {
            egui::Window::new("Confirm Target Drive Erase")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.set_min_width(360.0);
                    if let Some(idx) = self.selected_drive_idx {
                        if let Some(d) = self.drives.get(idx) {
                            ui.label(
                                RichText::new(format!(
                                    "You are about to overwrite {} ({})",
                                    d.model, d.id
                                ))
                                .size(14.0)
                                .strong()
                                .color(TEXT_MAIN),
                            );
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new(
                                    "All existing partitions and data on this device will be permanently erased.",
                                )
                                .size(12.0)
                                .color(ACCENT_WARN),
                            );
                            if is_win_iso && self.unattend_config.should_inject_unattend() {
                                ui.add_space(4.0);
                                ui.label(
                                    RichText::new(format!(
                                        "Windows Studio: \\AutoPilot\\ hash extractor & autounattend.xml active ({} features).",
                                        self.unattend_config.active_tweak_count()
                                    ))
                                    .size(11.5)
                                    .color(ACCENT_SUCCESS),
                                );
                            }
                        }
                    }
                    ui.add_space(14.0);
                    ui.horizontal(|ui| {
                        let yes_btn = egui::Button::new(
                            RichText::new("Erase & Flash Now")
                                .strong()
                                .color(Color32::WHITE),
                        )
                        .fill(ACCENT_DANGER)
                        .rounding(7.0);

                        if ui.add(yes_btn).clicked() {
                            self.show_confirm_modal = false;
                            self.start_flash();
                        }
                        if ui.button("Cancel").clicked() {
                            self.show_confirm_modal = false;
                        }
                    });
                });
        }

        // RESET / FORMAT USB MODAL
        if self.show_reset_modal {
            egui::Window::new("Reset & Format USB Drive to ExFAT")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.set_min_width(360.0);
                    if let Some(idx) = self.selected_drive_idx {
                        if let Some(d) = self.drives.get(idx) {
                            ui.label(
                                RichText::new(format!(
                                    "Restore {} ({}) [{}] to full capacity?",
                                    d.model,
                                    d.id,
                                    format_bytes(d.size_bytes)
                                ))
                                .size(14.0)
                                .strong()
                                .color(TEXT_MAIN),
                            );
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new(
                                    "This wipes all MBR, GPT, and Backup GPT boot tables and formats the drive as a clean ExFAT volume.",
                                )
                                .size(12.0)
                                .color(ACCENT_WARN),
                            );
                        }
                    }
                    ui.add_space(14.0);
                    ui.horizontal(|ui| {
                        let fmt_btn = egui::Button::new(
                            RichText::new("Wipe & Format ExFAT")
                                .strong()
                                .color(Color32::WHITE),
                        )
                        .fill(ACCENT_PRIMARY)
                        .rounding(7.0);

                        if ui.add(fmt_btn).clicked() {
                            self.show_reset_modal = false;
                            self.start_reset_drive();
                        }
                        if ui.button("Cancel").clicked() {
                            self.show_reset_modal = false;
                        }
                    });
                });
        }


        // ABOUT BOOTLITE STUDIO MODAL
        if self.show_about_modal {
            egui::Window::new("About BootLite")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.set_min_width(520.0);
                    ui.set_max_width(520.0);

                    ui.horizontal(|ui| {
                        draw_brand_logo(ui);
                        ui.add_space(6.0);
                        ui.vertical(|ui| {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("BootLite Studio").size(16.0).strong().color(TEXT_MAIN));
                                draw_pill(ui, "v0.6.9", Color32::from_rgb(30, 58, 138), ACCENT_GLOW);
                            });
                            ui.label(RichText::new("High-Performance Native Rust USB Flasher & Windows Deployment Studio").size(11.0).color(TEXT_SUB));
                        });
                    });

                    ui.add_space(6.0);
                    ui.separator();
                    ui.add_space(4.0);

                    ui.label(RichText::new("👤 CREATOR & CREDITS").size(11.5).strong().color(ACCENT_GLOW));
                    ui.label(RichText::new("• Created & Engineered by: Naman Rathi (@namanrathi07)\n• License: MIT License (100% Free & Open-Source)\n• Repository: https://github.com/namanrathi07/bootlite").size(11.0).color(TEXT_MAIN));

                    ui.add_space(4.0);
                    ui.label(RichText::new("🛠️ ARCHITECTURE & TECH STACK").size(11.5).strong().color(ACCENT_GLOW));
                    ui.label(RichText::new("Built from scratch in 100% Native Rust (~4 MB binary) with zero C runtime dependencies:\n• bootlite-core: Raw sector I/O engine, decompression pipelines (.xz, .zst, .bz2, .gz),\n  Windows 10/11 UDF UEFI builder, autounattend.xml engine & AutoPilot extractor.\n• bootlite-gui: GPU-accelerated native desktop studio powered by egui.\n• bootlite-cli: Headless command-line interface for server automation.").size(10.5).color(TEXT_SUB));

                    ui.add_space(4.0);
                    ui.label(RichText::new("🛡️ SAFETY & VERIFICATION").size(11.5).strong().color(ACCENT_SUCCESS));
                    ui.label(RichText::new("• 3-OS Kernel Lockout: Physically blocks internal system boot drives across platforms.\n• Deferred Sector-0 Commit: Writes MBR/GPT boot records only after verifying payload integrity.\n• Fast Verify (~3s): Spot-checks boot records and cryptographic sample blocks across NAND flash.").size(10.5).color(TEXT_SUB));

                    ui.add_space(10.0);
                    ui.separator();
                    ui.horizontal(|ui| {
                        if small_slate_button(ui, "🌐 Open GitHub Repo").clicked() {
                            open_external_url("https://github.com/namanrathi07/bootlite");
                        }
                        if small_slate_button(ui, "🐛 Report an Issue").clicked() {
                            open_external_url("https://github.com/namanrathi07/bootlite/issues/new/choose");
                        }
                        if small_slate_button(ui, "📋 Copy Info").clicked() {
                            ctx.copy_text("BootLite v0.6.9 by Naman Rathi (https://github.com/namanrathi07/bootlite)".to_string());
                        }

                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let close_btn = egui::Button::new(RichText::new("Close").strong().color(Color32::WHITE))
                                .fill(ACCENT_PRIMARY)
                                .rounding(6.0);
                            if ui.add(close_btn).clicked() {
                                self.show_about_modal = false;
                            }
                        });
                    });
                });
        }

        // CLOSE-WHILE-FLASHING GUARD MODAL
        if self.show_exit_modal {
            egui::Window::new("Flash Operation in Progress")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.set_min_width(350.0);
                    ui.label(
                        RichText::new("BootLite is currently writing or verifying a USB drive.")
                            .size(13.5)
                            .strong()
                            .color(TEXT_MAIN),
                    );
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(
                            "Closing now will abort the operation and leave the USB drive unbootable.",
                        )
                        .size(12.0)
                        .color(ACCENT_WARN),
                    );
                    ui.add_space(14.0);
                    ui.horizontal(|ui| {
                        let abort_btn = egui::Button::new(
                            RichText::new("Abort Flash & Exit")
                                .strong()
                                .color(Color32::WHITE),
                        )
                        .fill(ACCENT_DANGER)
                        .rounding(7.0);

                        if ui.add(abort_btn).clicked() {
                            self.cancel_flag.store(true, Ordering::Relaxed);
                            self.allow_close = true;
                            self.show_exit_modal = false;
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                        if ui.button("Continue Flashing").clicked() {
                            self.show_exit_modal = false;
                        }
                    });
                });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_formatting_helpers() {
        assert_eq!(format_bytes(512 * 1024 * 1024), "512.0 MB");
        assert_eq!(format_bytes(2 * 1024 * 1024 * 1024), "2.00 GB");
        assert_eq!(format_duration(65), "01:05");
        assert_eq!(format_duration(3661), "01:01:01");
        assert_eq!(truncate_middle("short.iso", 20), "short.iso");
        assert_eq!(
            truncate_middle("very_long_filename_ubuntu_24_04.iso", 16),
            "very_l..._04.iso"
        );
    }

    #[test]
    fn test_build_window_icon_dimensions() {
        let icon = build_window_icon();
        assert_eq!(icon.width, 64);
        assert_eq!(icon.height, 64);
        assert_eq!(icon.rgba.len(), 64 * 64 * 4);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn test_escape_applescript_shell_arg() {
        let escaped = escape_applescript_shell_arg("/Users/test/My \"ISO\" $1/win'11.iso");
        assert!(escaped.contains("\\\""));
        assert!(!escaped.ends_with('\\'));
    }
}
