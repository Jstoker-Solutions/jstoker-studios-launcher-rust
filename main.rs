mod catalog;
mod installer;

use catalog::{load_manifest, GameEntry};
use eframe::egui;
use gilrs::{Button, EventType, Gilrs};
use installer::{install_entry, InstallProgress};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use sysinfo::{Disks, System};
use tokio::runtime::Runtime;

#[cfg(windows)]
use windows::core::PCWSTR;
#[cfg(windows)]
use windows::Win32::Storage::FileSystem::GetLogicalDrives;
#[cfg(windows)]
use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
#[cfg(windows)]
use windows::Win32::UI::Shell::ShellExecuteW;
#[cfg(windows)]
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

const CONFIG_PATH: &str = "launcher_config.json";

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct GameLaunchConfig {
    #[serde(default)]
    extra_args: String,
    #[serde(default)]
    blocked_by_parent: bool,
    #[serde(default)]
    custom_repo_url: String,
    #[serde(default)]
    selected_version: String,
    #[serde(default)]
    installed_versions: Vec<String>,
    #[serde(default)]
    install_root_override: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CustomGameEntry {
    id: String,
    name: String,
    version: String,
    folder_path: String,
    executable_path: String,
    #[serde(default)]
    args: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LauncherConfig {
    #[serde(default = "default_dark_mode")]
    dark_mode: bool,
    #[serde(default)]
    battery_saver: bool,
    #[serde(default = "default_saver_threshold")]
    battery_saver_threshold: u8,
    #[serde(default)]
    big_picture: bool,
    #[serde(default)]
    parental_enabled: bool,
    #[serde(default)]
    parental_pin: String,
    #[serde(default)]
    school_time: bool,
    #[serde(default)]
    screen_time_enabled: bool,
    #[serde(default = "default_screen_limit")]
    screen_time_limit_mins: u32,
    #[serde(default)]
    screen_time_used_secs: u64,
    #[serde(default)]
    per_game: HashMap<String, GameLaunchConfig>,
    #[serde(default)]
    custom_games: Vec<CustomGameEntry>,
}

fn default_dark_mode() -> bool {
    true
}
fn default_saver_threshold() -> u8 {
    25
}
fn default_screen_limit() -> u32 {
    60
}

impl Default for LauncherConfig {
    fn default() -> Self {
        Self {
            dark_mode: true,
            battery_saver: false,
            battery_saver_threshold: 25,
            big_picture: false,
            parental_enabled: false,
            parental_pin: String::new(),
            school_time: false,
            screen_time_enabled: false,
            screen_time_limit_mins: 60,
            screen_time_used_secs: 0,
            per_game: HashMap::new(),
            custom_games: Vec::new(),
        }
    }
}

impl LauncherConfig {
    fn load() -> Self {
        fs::read_to_string(CONFIG_PATH)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    fn save(&self) {
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let _ = fs::write(CONFIG_PATH, json);
        }
    }
}

#[derive(Debug, Clone)]
struct BatteryState {
    has_battery: bool,
    charging: bool,
    percent: Option<u8>,
}

#[derive(Debug, Clone)]
struct NetworkStatus {
    summary: String,
}

#[derive(Debug, Clone)]
struct SystemSpecs {
    cpu_summary: String,
    ram_summary: String,
    gpu_summary: String,
    storage_lines: Vec<String>,
    battery: BatteryState,
    network: NetworkStatus,
}

#[derive(PartialEq, Clone, Copy)]
enum ActiveView {
    Library,
    AllGames,
    Settings,
}

#[derive(PartialEq, Clone, Copy)]
enum SettingsTab {
    General,
    VersionsAndStorage,
    CustomGames,
    SystemInfo,
    Parental,
}

#[derive(Clone)]
struct UnifiedGame {
    id: String,
    name: String,
    manifest_version: String,
    active_version: String,
    executable: String,
    install_dir: String,
    root_install_dir: String,
    args: Vec<String>,
    is_custom: bool,
    custom_index: Option<usize>,
}

struct LauncherApp {
    rt: Runtime,
    gilrs: Option<Gilrs>,
    manifest_games: Vec<GameEntry>,
    selected_idx: usize,
    active_view: ActiveView,
    settings_tab: SettingsTab,
    config: LauncherConfig,

    new_game_name: String,
    new_game_version: String,
    new_game_folder: String,
    new_game_exe: String,

    new_version_tag: String,
    target_drive_letter: String,

    sys_info: System,
    disks: Disks,
    specs: SystemSpecs,
    last_specs_refresh: Instant,
    bg_info_rx: Option<Receiver<(String, NetworkStatus)>>,
    clock_text: String,
    last_clock_refresh: Instant,

    parental_unlocked: bool,
    pin_input: String,
    pin_error: String,

    install_rx: Option<Receiver<InstallProgress>>,
    is_installing: bool,
    status_msg: String,
    crash_modal_open: bool,
    game_crashed_open: bool,
    crash_details: String,
    child: Option<Child>,
    running_game_name: String,
    expected_stop: bool,
    last_tick: Instant,
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

// Fast, zero-subprocess local time formatting (avoids spawning PowerShell every second)
fn format_local_datetime() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    // Local offset via Windows GetTimeZoneInformation when available
    #[cfg(windows)]
    let local_secs = {
        use windows::Win32::System::Time::{GetTimeZoneInformation, TIME_ZONE_INFORMATION};
        let mut tzi = TIME_ZONE_INFORMATION::default();
        let _ = unsafe { GetTimeZoneInformation(&mut tzi) };
        let offset_mins = -(tzi.Bias as i64);
        (now as i64 + offset_mins * 60).max(0) as u64
    };

    #[cfg(not(windows))]
    let local_secs = now;

    let days = local_secs / 86400;
    let rem = local_secs % 86400;
    let hh = rem / 3600;
    let mm = (rem % 3600) / 60;
    let ss = rem % 60;

    // Civil date from days since 1970-01-01 (Howard Hinnant algorithm)
    let z = days as i64 + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };

    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        year, m, d, hh, mm, ss
    )
}

#[cfg(windows)]
fn query_network_blocking() -> NetworkStatus {
    if let Ok(out) = Command::new("netsh")
        .args(["wlan", "show", "interfaces"])
        .output()
    {
        let text = String::from_utf8_lossy(&out.stdout);
        let mut connected = false;
        let mut ssid: Option<String> = None;

        for line in text.lines() {
            let trimmed = line.trim();
            if let Some((k, v)) = trimmed.split_once(':') {
                let key = k.trim().to_lowercase();
                let val = v.trim();
                if key == "state" && val.eq_ignore_ascii_case("connected") {
                    connected = true;
                } else if key == "ssid" && !key.contains("bssid") && !val.is_empty() {
                    ssid = Some(val.to_string());
                }
            }
        }

        if connected {
            return NetworkStatus {
                summary: match ssid {
                    Some(name) => format!("Wi-Fi ({})", name),
                    None => "Wi-Fi (Connected)".to_string(),
                },
            };
        }
    }

    NetworkStatus {
        summary: "Ethernet / Connected".to_string(),
    }
}

#[cfg(not(windows))]
fn query_network_blocking() -> NetworkStatus {
    NetworkStatus {
        summary: "Network".to_string(),
    }
}

#[cfg(windows)]
fn query_gpu_blocking() -> String {
    let output = Command::new("powershell")
        .args([
            "-NoProfile",
            "-Command",
            "Get-CimInstance Win32_VideoController | Select-Object -ExpandProperty Name",
        ])
        .output();
    if let Ok(out) = output {
        let text = String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|l| l.trim())
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join(", ");
        if !text.is_empty() {
            return text;
        }
    }
    "Windows Display Adapter".to_string()
}

#[cfg(not(windows))]
fn query_gpu_blocking() -> String {
    "Unknown GPU".to_string()
}

fn spawn_background_hw_query(rt: &Runtime) -> Receiver<(String, NetworkStatus)> {
    let (tx, rx) = mpsc::channel();
    rt.spawn(async move {
        let gpu = query_gpu_blocking();
        let net = query_network_blocking();
        let _ = tx.send((gpu, net));
    });
    rx
}

#[cfg(windows)]
fn query_battery_windows() -> BatteryState {
    unsafe {
        let mut status = SYSTEM_POWER_STATUS::default();
        if GetSystemPowerStatus(&mut status).is_ok() {
            let has_battery = (status.BatteryFlag & 128) == 0 && status.BatteryLifePercent != 255;
            let charging = (status.ACLineStatus == 1) || ((status.BatteryFlag & 8) != 0);
            let percent = if status.BatteryLifePercent <= 100 {
                Some(status.BatteryLifePercent)
            } else {
                None
            };
            return BatteryState {
                has_battery,
                charging,
                percent,
            };
        }
    }
    BatteryState {
        has_battery: false,
        charging: true,
        percent: None,
    }
}

#[cfg(not(windows))]
fn query_battery_windows() -> BatteryState {
    BatteryState {
        has_battery: false,
        charging: true,
        percent: None,
    }
}

#[cfg(windows)]
fn available_drives_windows() -> Vec<String> {
    let mut drives = Vec::new();
    unsafe {
        let mask = GetLogicalDrives();
        for i in 0..26u32 {
            if (mask & (1 << i)) != 0 {
                let letter = (b'A' + (i as u8)) as char;
                drives.push(format!("{}:", letter));
            }
        }
    }
    if drives.is_empty() {
        drives.push("C:".to_string());
    }
    drives
}

#[cfg(not(windows))]
fn available_drives_windows() -> Vec<String> {
    vec!["C:".to_string()]
}

#[cfg(windows)]
fn shell_run_uac(file: &str, args: &str) -> Result<(), String> {
    unsafe {
        let verb = to_wide("runas");
        let f_wide = to_wide(file);
        let a_wide = to_wide(args);
        let code = ShellExecuteW(
            None,
            PCWSTR(verb.as_ptr()),
            PCWSTR(f_wide.as_ptr()),
            PCWSTR(a_wide.as_ptr()),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
        if (code.0 as isize) > 32 {
            Ok(())
        } else {
            Err(format!(
                "UAC / ShellExecuteW failed (code {})",
                code.0 as isize
            ))
        }
    }
}

#[cfg(not(windows))]
fn shell_run_uac(_file: &str, _args: &str) -> Result<(), String> {
    Err("UAC elevation is only supported on Windows.".to_string())
}

fn collect_system_specs(
    sys: &mut System,
    disks: &mut Disks,
    gpu_cached: &str,
    network_cached: &NetworkStatus,
) -> SystemSpecs {
    sys.refresh_cpu_usage();
    sys.refresh_memory();
    disks.refresh();

    let cpu_name = sys
        .cpus()
        .first()
        .map(|c| c.brand().trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Processor".to_string());
    let cpu_usage = sys.global_cpu_usage();
    let cpu_summary = format!(
        "{} ({} cores, {:.1}% load)",
        cpu_name,
        sys.cpus().len(),
        cpu_usage
    );

    let used_gb = sys.used_memory() as f64 / (1024.0 * 1024.0 * 1024.0);
    let total_gb = sys.total_memory() as f64 / (1024.0 * 1024.0 * 1024.0);
    let ram_summary = format!("{:.1} GB / {:.1} GB", used_gb, total_gb);

    let mut storage_lines = Vec::new();
    for d in disks.list() {
        let total = d.total_space() as f64 / (1024.0 * 1024.0 * 1024.0);
        let avail = d.available_space() as f64 / (1024.0 * 1024.0 * 1024.0);
        let mount = d.mount_point().to_string_lossy().to_string();
        let label = d.name().to_string_lossy().to_string();
        storage_lines.push(format!(
            "{} ({}) — {:.1} GB free / {:.1} GB total",
            mount,
            if label.is_empty() { "Drive" } else { &label },
            avail,
            total
        ));
    }
    if storage_lines.is_empty() {
        storage_lines.push("No disk info available".to_string());
    }

    let battery = query_battery_windows();

    SystemSpecs {
        cpu_summary,
        ram_summary,
        gpu_summary: gpu_cached.to_string(),
        storage_lines,
        battery,
        network: network_cached.clone(),
    }
}

fn clear_readonly_recursive(path: &Path) {
    if let Ok(meta) = fs::symlink_metadata(path) {
        let mut perms = meta.permissions();
        perms.set_readonly(false);
        let _ = fs::set_permissions(path, perms);
        if path.is_dir() {
            if let Ok(entries) = fs::read_dir(path) {
                for e in entries.flatten() {
                    clear_readonly_recursive(&e.path());
                }
            }
        }
    }
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let path = entry.path();
        let target = dst.join(entry.file_name());
        if path.is_dir() {
            copy_dir_recursive(&path, &target)?;
        } else {
            fs::copy(&path, &target)?;
        }
    }
    Ok(())
}

impl LauncherApp {
    fn new() -> Self {
        let rt = Runtime::new().expect("Failed to start Tokio runtime");
        let gilrs = Gilrs::new().ok();
        let manifest_games = load_manifest(Path::new("games_manifest.json")).unwrap_or_else(|err| {
            eprintln!("Manifest notice: {}", err);
            Vec::new()
        });
        let config = LauncherConfig::load();

        let mut sys_info = System::new();
        sys_info.refresh_memory();
        let mut disks = Disks::new_with_refreshed_list();
        let init_net = NetworkStatus {
            summary: "Checking network...".to_string(),
        };
        let specs = collect_system_specs(&mut sys_info, &mut disks, "Detecting GPU...", &init_net);
        let bg_rx = spawn_background_hw_query(&rt);

        let drives = available_drives_windows();
        let default_drive = drives
            .into_iter()
            .find(|d| !d.starts_with('C'))
            .unwrap_or_else(|| "C:".to_string());

        Self {
            rt,
            gilrs,
            manifest_games,
            selected_idx: 0,
            active_view: ActiveView::Library,
            settings_tab: SettingsTab::General,
            config,
            new_game_name: String::new(),
            new_game_version: "1.0.0".to_string(),
            new_game_folder: String::new(),
            new_game_exe: String::new(),
            new_version_tag: String::new(),
            target_drive_letter: default_drive,
            sys_info,
            disks,
            specs,
            last_specs_refresh: Instant::now(),
            bg_info_rx: Some(bg_rx),
            clock_text: format_local_datetime(),
            last_clock_refresh: Instant::now(),
            parental_unlocked: false,
            pin_input: String::new(),
            pin_error: String::new(),
            install_rx: None,
            is_installing: false,
            status_msg: "Ready".to_string(),
            crash_modal_open: false,
            game_crashed_open: false,
            crash_details: String::new(),
            child: None,
            running_game_name: String::new(),
            expected_stop: false,
            last_tick: Instant::now(),
        }
    }

    fn all_games(&self) -> Vec<UnifiedGame> {
        let mut list = Vec::new();
        for g in &self.manifest_games {
            let cfg = self.config.per_game.get(&g.id);
            let active_ver = cfg
                .and_then(|c| {
                    if c.selected_version.is_empty() {
                        None
                    } else {
                        Some(c.selected_version.clone())
                    }
                })
                .unwrap_or_else(|| g.version.clone());

            let root_dir = cfg
                .and_then(|c| c.install_root_override.clone())
                .unwrap_or_else(|| g.install_dir.clone());

            let effective_dir = if active_ver != g.version {
                Path::new(&root_dir)
                    .join("versions")
                    .join(&active_ver)
                    .to_string_lossy()
                    .to_string()
            } else {
                root_dir.clone()
            };

            let exe_name = Path::new(&g.executable)
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| g.executable.clone());

            let candidate_exe = Path::new(&effective_dir)
                .join(&exe_name)
                .to_string_lossy()
                .to_string();

            let effective_exe = if Path::new(&candidate_exe).exists() {
                candidate_exe
            } else if Path::new(&root_dir).join(&exe_name).exists() {
                Path::new(&root_dir)
                    .join(&exe_name)
                    .to_string_lossy()
                    .to_string()
            } else {
                g.executable.clone()
            };

            list.push(UnifiedGame {
                id: g.id.clone(),
                name: g.name.clone(),
                manifest_version: g.version.clone(),
                active_version: active_ver,
                executable: effective_exe,
                install_dir: effective_dir,
                root_install_dir: root_dir,
                args: g.args.clone(),
                is_custom: false,
                custom_index: None,
            });
        }

        for (idx, cg) in self.config.custom_games.iter().enumerate() {
            list.push(UnifiedGame {
                id: cg.id.clone(),
                name: cg.name.clone(),
                manifest_version: cg.version.clone(),
                active_version: cg.version.clone(),
                executable: cg.executable_path.clone(),
                install_dir: cg.folder_path.clone(),
                root_install_dir: cg.folder_path.clone(),
                args: cg.args.clone(),
                is_custom: true,
                custom_index: Some(idx),
            });
        }

        list
    }

    fn effective_dark_mode(&self) -> bool {
        if self.config.battery_saver {
            true
        } else {
            self.config.dark_mode
        }
    }

    fn update_clock_and_specs(&mut self) {
        if self.last_clock_refresh.elapsed() >= Duration::from_secs(1) {
            self.last_clock_refresh = Instant::now();
            self.clock_text = format_local_datetime();
        }

        if let Some(rx) = &self.bg_info_rx {
            if let Ok((gpu, net)) = rx.try_recv() {
                self.specs.gpu_summary = gpu;
                self.specs.network = net;
                self.bg_info_rx = None;
            }
        }

        if self.last_specs_refresh.elapsed() >= Duration::from_secs(5) {
            self.last_specs_refresh = Instant::now();
            let gpu = self.specs.gpu_summary.clone();
            let net = self.specs.network.clone();
            self.specs = collect_system_specs(&mut self.sys_info, &mut self.disks, &gpu, &net);

            if self.bg_info_rx.is_none() {
                self.bg_info_rx = Some(spawn_background_hw_query(&self.rt));
            }

            if self.specs.battery.has_battery && !self.specs.battery.charging {
                if let Some(pct) = self.specs.battery.percent {
                    if pct <= self.config.battery_saver_threshold && !self.config.battery_saver {
                        self.config.battery_saver = true;
                        self.config.dark_mode = true;
                        self.config.save();
                        self.status_msg = format!("Battery Saver enabled automatically at {}%", pct);
                    }
                }
            }
        }
    }

    fn open_windows_settings(&mut self) {
        match Command::new("cmd")
            .args(["/C", "start", "", "ms-settings:"])
            .spawn()
        {
            Ok(_) => self.status_msg = "Opened Windows Settings".to_string(),
            Err(e) => self.status_msg = format!("Failed to open Windows Settings: {}", e),
        }
    }

    fn apply_studio_theme(&self, ctx: &egui::Context) {
        let mut style = (*ctx.style()).clone();
        let radius = egui::Rounding::same(4.0);
        let dark = self.effective_dark_mode();

        style.visuals = if dark {
            let mut v = egui::Visuals::dark();
            v.extreme_bg_color = egui::Color32::BLACK;
            v.panel_fill = egui::Color32::from_rgb(17, 17, 17);
            v.window_fill = egui::Color32::from_rgb(17, 17, 17);
            v.faint_bg_color = egui::Color32::from_rgb(34, 34, 34);
            v.widgets.noninteractive.bg_fill = egui::Color32::from_rgb(17, 17, 17);
            v.widgets.noninteractive.bg_stroke =
                egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(51, 51, 51));
            v.widgets.inactive.bg_fill = egui::Color32::from_rgb(34, 34, 34);
            v.widgets.inactive.bg_stroke =
                egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(68, 68, 68));
            v.widgets.hovered.bg_fill = egui::Color32::from_rgb(51, 51, 51);
            v.widgets.hovered.bg_stroke =
                egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(0, 136, 255));
            v.widgets.active.bg_fill = egui::Color32::from_rgb(0, 68, 136);
            v.widgets.active.fg_stroke = egui::Stroke::new(1.0_f32, egui::Color32::WHITE);
            v.selection.bg_fill = egui::Color32::from_rgb(0, 102, 204);
            v.widgets.noninteractive.rounding = radius;
            v.widgets.inactive.rounding = radius;
            v.widgets.hovered.rounding = radius;
            v.widgets.active.rounding = radius;
            v
        } else {
            let mut v = egui::Visuals::light();
            v.extreme_bg_color = egui::Color32::WHITE;
            v.panel_fill = egui::Color32::from_rgb(244, 244, 244);
            v.window_fill = egui::Color32::from_rgb(249, 249, 249);
            v.faint_bg_color = egui::Color32::from_rgb(235, 235, 235);
            v.widgets.noninteractive.bg_stroke =
                egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(204, 204, 204));
            v.widgets.inactive.bg_fill = egui::Color32::from_rgb(255, 255, 255);
            v.widgets.inactive.bg_stroke =
                egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(204, 204, 204));
            v.widgets.hovered.bg_fill = egui::Color32::from_rgb(224, 224, 224);
            v.widgets.active.bg_fill = egui::Color32::from_rgb(0, 102, 204);
            v.widgets.active.fg_stroke = egui::Stroke::new(1.0_f32, egui::Color32::WHITE);
            v.selection.bg_fill = egui::Color32::from_rgb(204, 229, 255);
            v.widgets.noninteractive.rounding = radius;
            v.widgets.inactive.rounding = radius;
            v.widgets.hovered.rounding = radius;
            v.widgets.active.rounding = radius;
            v
        };

        style.spacing.item_spacing = egui::vec2(10.0, 10.0);
        style.spacing.button_padding = egui::vec2(14.0, 6.0);
        ctx.set_style(style);
    }

    fn panel_box(&self, ctx: &egui::Context) -> egui::Frame {
        let border = if self.effective_dark_mode() {
            egui::Color32::from_rgb(51, 51, 51)
        } else {
            egui::Color32::from_rgb(204, 204, 204)
        };
        egui::Frame::none()
            .fill(ctx.style().visuals.window_fill)
            .stroke(egui::Stroke::new(1.0_f32, border))
            .rounding(egui::Rounding::same(6.0))
            .inner_margin(egui::Margin::same(16.0))
    }

    fn play_button(&self, label: &str) -> egui::Button<'_> {
        egui::Button::new(egui::RichText::new(label).strong().color(egui::Color32::WHITE))
            .fill(egui::Color32::from_rgb(0, 128, 0))
            .stroke(egui::Stroke::new(1.0_f32, egui::Color32::WHITE))
            .rounding(egui::Rounding::same(2.0))
    }

    fn kill_button(&self, label: &str) -> egui::Button<'_> {
        egui::Button::new(egui::RichText::new(label).strong().color(egui::Color32::WHITE))
            .fill(egui::Color32::from_rgb(179, 0, 0))
            .stroke(egui::Stroke::new(1.0_f32, egui::Color32::WHITE))
            .rounding(egui::Rounding::same(2.0))
    }

    fn restart_button(&self, label: &str) -> egui::Button<'_> {
        egui::Button::new(egui::RichText::new(label).strong().color(egui::Color32::WHITE))
            .fill(egui::Color32::from_rgb(179, 119, 0))
            .stroke(egui::Stroke::new(1.0_f32, egui::Color32::WHITE))
            .rounding(egui::Rounding::same(2.0))
    }

    fn game_cfg(&mut self, id: &str) -> &mut GameLaunchConfig {
        self.config.per_game.entry(id.to_string()).or_default()
    }

    fn check_parental_block(&self, game_id: &str) -> Option<&'static str> {
        if !self.config.parental_enabled {
            return None;
        }
        if self.config.school_time {
            return Some("Blocked by Parental Controls: School Time is active.");
        }
        if let Some(cfg) = self.config.per_game.get(game_id) {
            if cfg.blocked_by_parent {
                return Some("Blocked by Parental Controls: This game is restricted.");
            }
        }
        if self.config.screen_time_enabled {
            let limit_secs = (self.config.screen_time_limit_mins as u64) * 60;
            if self.config.screen_time_used_secs >= limit_secs {
                return Some("Blocked by Parental Controls: Daily screen time limit reached.");
            }
        }
        None
    }

    fn build_manifest_entry_for_install(
        &self,
        game: &UnifiedGame,
        version_tag: &str,
    ) -> Option<GameEntry> {
        let base = self.manifest_games.iter().find(|g| g.id == game.id)?;
        let cfg = self.config.per_game.get(&game.id);
        let url = cfg
            .and_then(|c| {
                if c.custom_repo_url.trim().is_empty() {
                    None
                } else {
                    Some(c.custom_repo_url.trim().to_string())
                }
            })
            .unwrap_or_else(|| base.download_url.clone());

        let install_dir = if version_tag == base.version {
            game.root_install_dir.clone()
        } else {
            Path::new(&game.root_install_dir)
                .join("versions")
                .join(version_tag)
                .to_string_lossy()
                .to_string()
        };

        let exe_file = Path::new(&base.executable)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| base.executable.clone());
        let executable = Path::new(&install_dir)
            .join(exe_file)
            .to_string_lossy()
            .to_string();

        Some(GameEntry {
            id: base.id.clone(),
            name: base.name.clone(),
            version: version_tag.to_string(),
            kind: base.kind.clone(),
            download_url: url,
            sha256: base.sha256.clone(),
            install_dir,
            executable,
            args: base.args.clone(),
        })
    }

    fn start_install_version(&mut self, game: &UnifiedGame, version_tag: &str) {
        let ver_trimmed = version_tag.trim();
        let tag_to_use = if ver_trimmed.is_empty() {
            game.manifest_version.as_str()
        } else {
            ver_trimmed
        };

        let Some(entry) = self.build_manifest_entry_for_install(game, tag_to_use) else {
            self.status_msg = "Custom games do not use remote installer packages.".to_string();
            return;
        };

        let cfg = self.game_cfg(&game.id);
        if !cfg.installed_versions.contains(&tag_to_use.to_string()) {
            cfg.installed_versions.push(tag_to_use.to_string());
        }
        cfg.selected_version = tag_to_use.to_string();
        self.config.save();

        let (tx, rx) = mpsc::channel();
        self.install_rx = Some(rx);
        self.is_installing = true;
        self.status_msg = format!("Installing {} ({})...", entry.name, entry.version);

        self.rt.spawn(async move {
            install_entry(entry, move |progress| {
                let _ = tx.send(progress);
            })
            .await;
        });
    }

    fn uninstall_version(&mut self, game: &UnifiedGame, ver: &str) {
        self.expected_stop = true;
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        self.running_game_name.clear();

        let ver_dir = Path::new(&game.root_install_dir).join("versions").join(ver);
        let mut candidates: Vec<PathBuf> = Vec::new();
        if ver_dir.exists() {
            candidates.push(ver_dir);
        }
        if ver == game.manifest_version && Path::new(&game.root_install_dir).exists() {
            candidates.push(PathBuf::from(&game.root_install_dir));
        }
        if candidates.is_empty() && Path::new(&game.install_dir).exists() {
            candidates.push(PathBuf::from(&game.install_dir));
        }

        for dir in candidates {
            clear_readonly_recursive(&dir);
            if let Err(e) = fs::remove_dir_all(&dir) {
                let needs_uac = !dir.to_string_lossy().to_uppercase().starts_with("C:");
                if needs_uac {
                    let cmd_args = format!("/C rmdir /S /Q \"{}\"", dir.display());
                    if let Err(uac_err) = shell_run_uac("cmd.exe", &cmd_args) {
                        self.status_msg = format!("Uninstall failed ({}): {}", e, uac_err);
                        return;
                    }
                    self.status_msg = format!(
                        "Requested UAC elevation to uninstall {} ({})",
                        game.name, ver
                    );
                } else {
                    self.status_msg = format!("Uninstall failed for {}: {}", dir.display(), e);
                    return;
                }
            } else {
                self.status_msg = format!("Uninstalled {} version {}", game.name, ver);
            }
        }

        let default_ver = game.manifest_version.clone();
        let cfg = self.game_cfg(&game.id);
        cfg.installed_versions.retain(|v| v != ver);
        if cfg.selected_version == ver {
            cfg.selected_version = cfg
                .installed_versions
                .last()
                .cloned()
                .unwrap_or(default_ver);
        }
        self.config.save();
    }

    fn move_game_to_drive(&mut self, game: &UnifiedGame, drive: &str) {
        let drive_clean = drive.trim_end_matches(['\\', '/']);
        let dest_root = Path::new(&format!("{}\\", drive_clean))
            .join("JstokerStudios")
            .join(&game.id);

        if let Err(e) = fs::create_dir_all(&dest_root) {
            if !drive_clean.eq_ignore_ascii_case("C:") {
                let ps_cmd = format!(
                    "New-Item -ItemType Directory -Force -Path '{}' | Out-Null",
                    dest_root.display()
                );
                if let Err(uac_err) = shell_run_uac("powershell.exe", &ps_cmd) {
                    self.status_msg = format!("Drive folder create failed ({}): {}", e, uac_err);
                    return;
                }
            } else {
                self.status_msg = format!("Failed to create folder on {}: {}", drive_clean, e);
                return;
            }
        }

        let src_path = Path::new(&game.root_install_dir);
        let mut copy_failed_perm = false;
        if src_path.exists() {
            if let Err(_e) = copy_dir_recursive(src_path, &dest_root) {
                copy_failed_perm = true;
            }
        }

        if copy_failed_perm || !drive_clean.eq_ignore_ascii_case("C:") {
            if copy_failed_perm {
                let ps_move = format!(
                    "New-Item -ItemType Directory -Force -Path '{}' | Out-Null; Copy-Item -Path '{}\\*' -Destination '{}' -Recurse -Force",
                    dest_root.display(),
                    src_path.display(),
                    dest_root.display()
                );
                let _ = shell_run_uac("powershell.exe", &ps_move);
                self.status_msg = format!(
                    "Requested UAC elevation to move {} to {}",
                    game.name,
                    dest_root.display()
                );
            } else {
                self.status_msg = format!("Moved {} to {}", game.name, dest_root.display());
            }
        } else {
            self.status_msg = format!("Moved {} to {}", game.name, dest_root.display());
        }

        let exe_file = Path::new(&game.executable)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| game.executable.clone());
        let new_exe = dest_root.join(exe_file).to_string_lossy().to_string();

        if game.is_custom {
            if let Some(c_idx) = game.custom_index {
                if let Some(cg) = self.config.custom_games.get_mut(c_idx) {
                    cg.folder_path = dest_root.to_string_lossy().to_string();
                    if Path::new(&new_exe).exists() {
                        cg.executable_path = new_exe;
                    }
                }
            }
        } else {
            let cfg = self.game_cfg(&game.id);
            cfg.install_root_override = Some(dest_root.to_string_lossy().to_string());
        }
        self.config.save();
    }

    fn poll_install(&mut self) {
        let mut messages = Vec::new();
        if let Some(rx) = &self.install_rx {
            while let Ok(msg) = rx.try_recv() {
                messages.push(msg);
            }
        }

        let mut clear_rx = false;
        for msg in messages {
            match msg {
                InstallProgress::Downloading { downloaded, total } => {
                    let dl_mb = downloaded as f64 / (1024.0 * 1024.0);
                    self.status_msg = match total {
                        Some(t) if t > 0 => {
                            let tot_mb = t as f64 / (1024.0 * 1024.0);
                            let pct = (downloaded as f64 / t as f64) * 100.0;
                            format!("Downloading: {:.1} / {:.1} MB ({:.0}%)", dl_mb, tot_mb, pct)
                        }
                        _ => format!("Downloading: {:.1} MB", dl_mb),
                    };
                }
                InstallProgress::VerifyingHash => {
                    self.status_msg = "Verifying SHA-256 checksum...".to_string();
                }
                InstallProgress::Extracting => {
                    self.status_msg = "Extracting archive...".to_string();
                }
                InstallProgress::RunningInstaller => {
                    self.status_msg = "Running installer...".to_string();
                }
                InstallProgress::Completed { executable } => {
                    self.status_msg = format!("Installed: {}", executable);
                    self.is_installing = false;
                    clear_rx = true;
                }
                InstallProgress::Failed(err) => {
                    self.status_msg = format!("Install failed: {}", err);
                    self.is_installing = false;
                    clear_rx = true;
                    if self.config.big_picture {
                        self.crash_modal_open = true;
                    }
                }
            }
        }

        if clear_rx {
            self.install_rx = None;
        }
    }

    fn launch_game(&mut self, game: &UnifiedGame) {
        if let Some(reason) = self.check_parental_block(&game.id) {
            self.status_msg = reason.to_string();
            return;
        }

        let cfg = self.config.per_game.get(&game.id).cloned().unwrap_or_default();
        let mut args: Vec<String> = game.args.clone();
        for token in cfg.extra_args.split_whitespace() {
            args.push(token.to_string());
        }

        self.expected_stop = false;
        let mut cmd = Command::new(&game.executable);
        cmd.args(&args);
        if Path::new(&game.install_dir).exists() {
            cmd.current_dir(&game.install_dir);
        }

        match cmd.spawn() {
            Ok(child) => {
                self.child = Some(child);
                self.running_game_name = game.name.clone();
                self.status_msg = format!("Running {}", game.name);
            }
            Err(e) => {
                self.status_msg = format!("Failed to launch {}: {}", game.name, e);
                self.crash_details = format!("Failed to spawn {}: {}", game.name, e);
                if self.config.big_picture {
                    self.crash_modal_open = true;
                } else {
                    self.game_crashed_open = true;
                }
            }
        }
    }

    fn poll_child(&mut self) {
        let now = Instant::now();
        let dt = now.duration_since(self.last_tick);
        self.last_tick = now;

        if let Some(mut c) = self.child.take() {
            self.config.screen_time_used_secs += dt.as_secs();
            self.config.save();

            match c.try_wait() {
                Ok(Some(status)) => {
                    self.status_msg = "Ready".to_string();
                    let exit_code = status.code();
                    let failed_nonzero = match exit_code {
                        Some(0) => false,
                        Some(_) => true,
                        None => !status.success(),
                    };

                    if !self.expected_stop && failed_nonzero {
                        self.crash_details = format!(
                            "{} exited with non-zero code: {:?}",
                            self.running_game_name,
                            exit_code.unwrap_or(-1)
                        );
                        if self.config.big_picture {
                            self.crash_modal_open = true;
                        } else {
                            self.game_crashed_open = true;
                        }
                    }
                    self.running_game_name.clear();
                }
                Ok(None) => {
                    self.child = Some(c);
                }
                Err(e) => {
                    self.status_msg = "Ready".to_string();
                    if !self.expected_stop {
                        self.crash_details =
                            format!("Error waiting on {}: {}", self.running_game_name, e);
                        if self.config.big_picture {
                            self.crash_modal_open = true;
                        } else {
                            self.game_crashed_open = true;
                        }
                    }
                    self.running_game_name.clear();
                }
            }
        }
    }

    fn poll_gamepad(&mut self) {
        let mut pressed_buttons = Vec::new();
        if let Some(gilrs) = &mut self.gilrs {
            while let Some(event) = gilrs.next_event() {
                if let EventType::ButtonPressed(btn, _) = event.event {
                    pressed_buttons.push(btn);
                }
            }
        }

        let games = self.all_games();
        for btn in pressed_buttons {
            match btn {
                Button::South => {
                    if self.crash_modal_open {
                        self.crash_modal_open = false;
                    } else if self.game_crashed_open {
                        self.game_crashed_open = false;
                    } else if self.active_view == ActiveView::Library && !games.is_empty() {
                        let idx = self.selected_idx.min(games.len() - 1);
                        let entry = games[idx].clone();
                        if Path::new(&entry.executable).exists() && self.child.is_none() {
                            self.launch_game(&entry);
                        }
                    }
                }
                Button::DPadDown => {
                    if !games.is_empty() {
                        self.selected_idx = (self.selected_idx + 1) % games.len();
                    }
                }
                Button::DPadUp => {
                    if !games.is_empty() {
                        self.selected_idx = (self.selected_idx + games.len() - 1) % games.len();
                    }
                }
                _ => {}
            }
        }
    }
}

impl eframe::App for LauncherApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_install();
        self.poll_child();
        self.poll_gamepad();
        self.update_clock_and_specs();
        self.apply_studio_theme(ctx);

        // Gentle repaint cadence instead of spinning every 120ms
        let repaint_ms = if self.is_installing || self.child.is_some() {
            250
        } else {
            1000
        };
        ctx.request_repaint_after(Duration::from_millis(repaint_ms));

        if self.crash_modal_open {
            egui::CentralPanel::default()
                .frame(egui::Frame::none().fill(egui::Color32::from_rgb(17, 17, 17)))
                .show(ctx, |ui| {
                    ui.vertical_centered(|ui| {
                        ui.add_space(120.0);
                        ui.label(egui::RichText::new("⚠️").size(64.0));
                        ui.add_space(16.0);
                        ui.label(
                            egui::RichText::new("The Software was closed because a error occured")
                                .size(28.0)
                                .color(egui::Color32::WHITE),
                        );
                    });

                    let rect = ui.max_rect();
                    let btn_size = egui::vec2(120.0, 42.0);
                    let btn_rect = egui::Rect::from_min_size(
                        egui::pos2(rect.center().x - btn_size.x / 2.0, rect.bottom() - 80.0),
                        btn_size,
                    );
                    if ui.put(btn_rect, egui::Button::new("OK")).clicked() {
                        self.crash_modal_open = false;
                    }
                });
            return;
        }

        if self.game_crashed_open {
            egui::CentralPanel::default()
                .frame(egui::Frame::none().fill(egui::Color32::from_rgb(43, 0, 0)))
                .show(ctx, |ui| {
                    ui.vertical_centered(|ui| {
                        ui.add_space(90.0);
                        ui.label(
                            egui::RichText::new("Game Crashed")
                                .size(34.0)
                                .strong()
                                .color(egui::Color32::from_rgb(255, 85, 85)),
                        );
                        ui.add_space(12.0);
                        ui.label(
                            egui::RichText::new(&self.crash_details)
                                .size(16.0)
                                .color(egui::Color32::WHITE),
                        );
                        ui.add_space(28.0);
                        if ui.add(self.play_button("Back to Launcher")).clicked() {
                            self.game_crashed_open = false;
                        }
                    });
                });
            return;
        }

        let dark = self.effective_dark_mode();
        let header_bg = if dark {
            egui::Color32::from_rgb(0, 0, 128)
        } else {
            egui::Color32::from_rgb(224, 224, 224)
        };
        let header_fg = if dark {
            egui::Color32::WHITE
        } else {
            egui::Color32::BLACK
        };

        let bat_label = if self.specs.battery.has_battery {
            let pct_str = self
                .specs
                .battery
                .percent
                .map(|p| format!("{}%", p))
                .unwrap_or_else(|| "--%".to_string());
            let mode_str = if self.config.battery_saver {
                "Saver"
            } else if self.specs.battery.charging {
                "Charging"
            } else {
                "Battery"
            };
            format!("🔋 {} ({})", pct_str, mode_str)
        } else if self.config.battery_saver {
            "🔋 Saver On".to_string()
        } else {
            "🔌 AC".to_string()
        };

        egui::TopBottomPanel::top("studio_header")
            .exact_height(60.0)
            .frame(
                egui::Frame::none()
                    .fill(header_bg)
                    .inner_margin(egui::Margin::symmetric(20.0, 10.0)),
            )
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.label(
                            egui::RichText::new("Jstoker Studios Launcher")
                                .strong()
                                .size(17.0)
                                .color(header_fg),
                        );
                    });

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let bp_label = if self.config.big_picture {
                            "Exit Big Picture"
                        } else {
                            "Big Picture"
                        };
                        if ui
                            .add(
                                egui::Button::new(
                                    egui::RichText::new(bp_label).color(egui::Color32::WHITE),
                                )
                                .fill(egui::Color32::from_rgb(0, 68, 136))
                                .stroke(egui::Stroke::new(
                                    1.0_f32,
                                    egui::Color32::from_rgb(0, 136, 255),
                                )),
                            )
                            .clicked()
                        {
                            self.config.big_picture = !self.config.big_picture;
                            self.config.save();
                            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(
                                self.config.big_picture,
                            ));
                        }
                        ui.add_space(10.0);
                        ui.label(
                            egui::RichText::new(&self.clock_text)
                                .size(12.5)
                                .color(header_fg),
                        );
                        ui.add_space(10.0);
                        ui.label(
                            egui::RichText::new(&self.specs.network.summary)
                                .size(12.5)
                                .color(header_fg),
                        );
                        ui.add_space(10.0);
                        ui.label(
                            egui::RichText::new(bat_label)
                                .size(12.5)
                                .color(header_fg),
                        );
                    });
                });
            });

        egui::TopBottomPanel::bottom("studio_footer")
            .frame(
                egui::Frame::none()
                    .fill(header_bg)
                    .inner_margin(egui::Margin::symmetric(20.0, 8.0)),
            )
            .show(ctx, |ui| {
                ui.vertical_centered(|ui| {
                    ui.separator();
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new(format!("Status: {}", self.status_msg))
                                .size(13.0)
                                .color(header_fg),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(
                                egui::RichText::new("© 2026 Jstoker Studios. All rights reserved.")
                                    .size(13.0)
                                    .color(header_fg),
                            );
                        });
                    });
                });
            });

        // Collapse sidebar when in Settings in windowed mode so settings fit comfortably
        let collapse_sidebar =
            !self.config.big_picture && self.active_view == ActiveView::Settings;

        if !collapse_sidebar {
            egui::SidePanel::left("studio_sidebar")
                .exact_width(200.0)
                .resizable(false)
                .frame(
                    egui::Frame::none()
                        .fill(ctx.style().visuals.panel_fill)
                        .inner_margin(egui::Margin::same(10.0)),
                )
                .show(ctx, |ui| {
                    ui.add_space(6.0);
                    if ui
                        .selectable_label(self.active_view == ActiveView::Library, "🎮  Library")
                        .clicked()
                    {
                        self.active_view = ActiveView::Library;
                    }
                    if ui
                        .selectable_label(self.active_view == ActiveView::AllGames, "🗂  All Games")
                        .clicked()
                    {
                        self.active_view = ActiveView::AllGames;
                    }
                    if ui
                        .selectable_label(self.active_view == ActiveView::Settings, "⚙  Settings")
                        .clicked()
                    {
                        self.active_view = ActiveView::Settings;
                    }

                    ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                        ui.label(
                            egui::RichText::new(format!(
                                "Screen Time: {}m",
                                self.config.screen_time_used_secs / 60
                            ))
                            .size(13.0),
                        );
                        ui.label(egui::RichText::new("Version 26.4.2").size(14.0));
                    });
                });
        }

        let games = self.all_games();
        if !games.is_empty() && self.selected_idx >= games.len() {
            self.selected_idx = 0;
        }

        egui::CentralPanel::default()
            .frame(
                egui::Frame::none()
                    .fill(ctx.style().visuals.extreme_bg_color)
                    .inner_margin(egui::Margin::same(20.0)),
            )
            .show(ctx, |ui| match self.active_view {
                ActiveView::Library => {
                    if games.is_empty() {
                        self.panel_box(ctx).show(ui, |ui| {
                            ui.heading("Library");
                            ui.label("No games found in games_manifest.json or custom games.");
                        });
                        return;
                    }

                    let entry = games[self.selected_idx].clone();
                    let input_fg = if dark {
                        egui::Color32::from_rgb(0, 255, 0)
                    } else {
                        egui::Color32::from_rgb(0, 0, 170)
                    };

                    ui.vertical_centered(|ui| {
                        ui.heading(&entry.name);
                        ui.label(format!("Active Version: {}", entry.active_version));
                        ui.add_space(12.0);

                        self.panel_box(ctx).show(ui, |ui| {
                            ui.set_min_width(440.0);
                            let installed = Path::new(&entry.executable).exists();
                            ui.label(format!(
                                "Status: {}",
                                if installed { "Installed" } else { "Not Installed" }
                            ));
                            ui.label(format!("Folder: {}", entry.install_dir));
                            ui.label(format!("Executable: {}", entry.executable));
                            ui.add_space(10.0);

                            let cfg = self.game_cfg(&entry.id);
                            ui.label("Launch Arguments:");
                            if ui
                                .add(
                                    egui::TextEdit::singleline(&mut cfg.extra_args)
                                        .text_color(input_fg)
                                        .hint_text("Optional launch arguments..."),
                                )
                                .changed()
                            {
                                self.config.save();
                            }

                            ui.add_space(14.0);
                            ui.horizontal(|ui| {
                                if installed {
                                    if self.child.is_none() {
                                        if ui.add(self.play_button("Play")).clicked() {
                                            self.launch_game(&entry);
                                        }
                                        if !entry.is_custom {
                                            if ui.add(self.kill_button("Uninstall")).clicked() {
                                                let ver = entry.active_version.clone();
                                                self.uninstall_version(&entry, &ver);
                                            }
                                        }
                                    } else {
                                        if ui.add(self.kill_button("Terminate")).clicked() {
                                            self.expected_stop = true;
                                            if let Some(mut c) = self.child.take() {
                                                let _ = c.kill();
                                                let _ = c.wait();
                                            }
                                            self.running_game_name.clear();
                                            self.status_msg = "Terminated".to_string();
                                        }
                                        if ui.add(self.restart_button("Restart Game")).clicked() {
                                            self.expected_stop = true;
                                            if let Some(mut c) = self.child.take() {
                                                let _ = c.kill();
                                                let _ = c.wait();
                                            }
                                            self.running_game_name.clear();
                                            self.launch_game(&entry);
                                        }
                                    }
                                } else if !entry.is_custom {
                                    if ui
                                        .add_enabled(!self.is_installing, self.play_button("Install"))
                                        .clicked()
                                    {
                                        let ver = entry.active_version.clone();
                                        self.start_install_version(&entry, &ver);
                                    }
                                } else {
                                    ui.colored_label(
                                        egui::Color32::LIGHT_RED,
                                        "Selected executable not found.",
                                    );
                                }

                                if ui
                                    .add(
                                        egui::Button::new(
                                            egui::RichText::new("Quit Launcher & Game")
                                                .color(egui::Color32::WHITE),
                                        )
                                        .fill(egui::Color32::from_rgb(102, 0, 0))
                                        .stroke(egui::Stroke::new(
                                            1.0_f32,
                                            egui::Color32::from_rgb(255, 68, 68),
                                        )),
                                    )
                                    .clicked()
                                {
                                    self.expected_stop = true;
                                    if let Some(mut c) = self.child.take() {
                                        let _ = c.kill();
                                        let _ = c.wait();
                                    }
                                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                                }
                            });
                        });
                    });
                }
                ActiveView::AllGames => {
                    ui.heading("All Games & Apps");
                    ui.add_space(10.0);
                    if games.is_empty() {
                        ui.label("No games found in games_manifest.json.");
                    } else {
                        for (idx, g) in games.iter().enumerate() {
                            self.panel_box(ctx).show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.heading(&g.name);
                                    ui.label(format!(
                                        "v{} {}",
                                        g.active_version,
                                        if g.is_custom { "(Custom)" } else { "" }
                                    ));
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ui.add(self.play_button("Select")).clicked() {
                                                self.selected_idx = idx;
                                                self.active_view = ActiveView::Library;
                                            }
                                        },
                                    );
                                });
                            });
                        }
                    }
                }
                ActiveView::Settings => {
                    egui::ScrollArea::vertical().show(ui, |ui| {
                        self.panel_box(ctx).show(ui, |ui| {
                            ui.set_min_width(480.0);
                            ui.horizontal(|ui| {
                                if collapse_sidebar {
                                    if ui.button("⬅ Back to Library").clicked() {
                                        self.active_view = ActiveView::Library;
                                    }
                                }
                                ui.heading("Settings");
                            });
                            ui.add_space(8.0);

                            ui.horizontal_wrapped(|ui| {
                                if ui
                                    .selectable_label(
                                        self.settings_tab == SettingsTab::General,
                                        "General & Power",
                                    )
                                    .clicked()
                                {
                                    self.settings_tab = SettingsTab::General;
                                }
                                if ui
                                    .selectable_label(
                                        self.settings_tab == SettingsTab::VersionsAndStorage,
                                        "Versions & Drives",
                                    )
                                    .clicked()
                                {
                                    self.settings_tab = SettingsTab::VersionsAndStorage;
                                }
                                if ui
                                    .selectable_label(
                                        self.settings_tab == SettingsTab::CustomGames,
                                        "Custom Games",
                                    )
                                    .clicked()
                                {
                                    self.settings_tab = SettingsTab::CustomGames;
                                }
                                if ui
                                    .selectable_label(
                                        self.settings_tab == SettingsTab::SystemInfo,
                                        "System Info",
                                    )
                                    .clicked()
                                {
                                    self.settings_tab = SettingsTab::SystemInfo;
                                }
                                if ui
                                    .selectable_label(
                                        self.settings_tab == SettingsTab::Parental,
                                        "Parental Controls",
                                    )
                                    .clicked()
                                {
                                    self.settings_tab = SettingsTab::Parental;
                                }
                            });

                            ui.separator();
                            ui.add_space(10.0);

                            match self.settings_tab {
                                SettingsTab::General => {
                                    ui.horizontal(|ui| {
                                        if ui.add(self.play_button("Open Windows Settings")).clicked() {
                                            self.open_windows_settings();
                                        }
                                    });
                                    ui.add_space(10.0);

                                    let mut dark_val = self.config.dark_mode;
                                    if ui
                                        .add_enabled(
                                            !self.config.battery_saver,
                                            egui::Checkbox::new(&mut dark_val, "Dark Mode"),
                                        )
                                        .changed()
                                    {
                                        self.config.dark_mode = dark_val;
                                        self.config.save();
                                    }

                                    if ui
                                        .checkbox(
                                            &mut self.config.battery_saver,
                                            "Battery Saver (Forces Dark Mode)",
                                        )
                                        .changed()
                                    {
                                        if self.config.battery_saver {
                                            self.config.dark_mode = true;
                                        }
                                        self.config.save();
                                    }

                                    ui.horizontal(|ui| {
                                        ui.label("Auto Battery Saver Threshold (%):");
                                        if ui
                                            .add(
                                                egui::DragValue::new(
                                                    &mut self.config.battery_saver_threshold,
                                                )
                                                .range(5..=100),
                                            )
                                            .changed()
                                        {
                                            self.config.save();
                                        }
                                    });

                                    ui.add_space(8.0);
                                    ui.label(format!("Date & Time: {}", self.clock_text));
                                    ui.label(format!("Network: {}", self.specs.network.summary));
                                    let bat_status = if !self.specs.battery.has_battery {
                                        "No battery detected / AC Power".to_string()
                                    } else {
                                        format!(
                                            "{}% — {}",
                                            self.specs.battery.percent.unwrap_or(0),
                                            if self.specs.battery.charging {
                                                "Charging / AC"
                                            } else {
                                                "Discharging"
                                            }
                                        )
                                    };
                                    ui.label(format!("Battery Status: {}", bat_status));
                                }

                                SettingsTab::VersionsAndStorage => {
                                    if games.is_empty() {
                                        ui.label("No games available.");
                                    } else {
                                        let sel_idx = self.selected_idx.min(games.len() - 1);
                                        let active_game = games[sel_idx].clone();
                                        ui.heading(format!("{} — Versions & Storage", active_game.name));
                                        ui.label(format!(
                                            "Active Version: {}  |  Manifest Default: {}",
                                            active_game.active_version, active_game.manifest_version
                                        ));
                                        ui.label(format!(
                                            "Install Root: {}",
                                            active_game.root_install_dir
                                        ));
                                        ui.add_space(8.0);

                                        if !active_game.is_custom {
                                            let mut repo_url = self
                                                .config
                                                .per_game
                                                .get(&active_game.id)
                                                .map(|c| c.custom_repo_url.clone())
                                                .unwrap_or_default();
                                            let installed_vers = self
                                                .config
                                                .per_game
                                                .get(&active_game.id)
                                                .map(|c| c.installed_versions.clone())
                                                .unwrap_or_default();
                                            let saved_selected = self
                                                .config
                                                .per_game
                                                .get(&active_game.id)
                                                .map(|c| c.selected_version.clone())
                                                .unwrap_or_default();

                                            ui.label("Custom Repo / Installer URL (.zip or .exe):");
                                            if ui.text_edit_singleline(&mut repo_url).changed() {
                                                let c = self.game_cfg(&active_game.id);
                                                c.custom_repo_url = repo_url;
                                                self.config.save();
                                            }

                                            ui.add_space(10.0);
                                            ui.label("Beta / Version Branch:");
                                            let mut ver_options = vec![
                                                active_game.manifest_version.clone(),
                                                "beta".to_string(),
                                                "preview".to_string(),
                                            ];
                                            for v in &installed_vers {
                                                if !ver_options.contains(v) {
                                                    ver_options.push(v.clone());
                                                }
                                            }

                                            let mut chosen_ver = if saved_selected.is_empty() {
                                                active_game.manifest_version.clone()
                                            } else {
                                                saved_selected.clone()
                                            };

                                            ui.horizontal(|ui| {
                                                egui::ComboBox::from_id_salt("steam_version_combo")
                                                    .selected_text(&chosen_ver)
                                                    .show_ui(ui, |ui| {
                                                        for opt in &ver_options {
                                                            ui.selectable_value(
                                                                &mut chosen_ver,
                                                                opt.clone(),
                                                                opt,
                                                            );
                                                        }
                                                    });

                                                if chosen_ver != saved_selected {
                                                    let c = self.game_cfg(&active_game.id);
                                                    c.selected_version = chosen_ver.clone();
                                                    self.config.save();
                                                }

                                                if ui
                                                    .add_enabled(
                                                        !self.is_installing,
                                                        self.play_button("Install Selected"),
                                                    )
                                                    .clicked()
                                                {
                                                    self.start_install_version(&active_game, &chosen_ver);
                                                }

                                                if ui
                                                    .add(self.kill_button("Uninstall Selected"))
                                                    .clicked()
                                                {
                                                    self.uninstall_version(&active_game, &chosen_ver);
                                                }
                                            });

                                            ui.add_space(8.0);
                                            ui.horizontal(|ui| {
                                                ui.label("Custom Version Tag:");
                                                ui.text_edit_singleline(&mut self.new_version_tag);
                                                if ui
                                                    .add_enabled(
                                                        !self.is_installing,
                                                        egui::Button::new("Download Tag"),
                                                    )
                                                    .clicked()
                                                {
                                                    let tag = self.new_version_tag.trim().to_string();
                                                    if !tag.is_empty() {
                                                        self.start_install_version(&active_game, &tag);
                                                    }
                                                }
                                            });
                                        }

                                        ui.add_space(12.0);
                                        ui.separator();
                                        ui.add_space(8.0);
                                        ui.label("Move to Drive (<Drive>:\\JstokerStudios\\):");
                                        let drives = available_drives_windows();
                                        ui.horizontal(|ui| {
                                            egui::ComboBox::from_id_salt("target_drive_combo")
                                                .selected_text(&self.target_drive_letter)
                                                .show_ui(ui, |ui| {
                                                    for d in &drives {
                                                        ui.selectable_value(
                                                            &mut self.target_drive_letter,
                                                            d.clone(),
                                                            d,
                                                        );
                                                    }
                                                });

                                            if ui
                                                .add(self.restart_button("Move to Drive"))
                                                .clicked()
                                            {
                                                let drv = self.target_drive_letter.clone();
                                                self.move_game_to_drive(&active_game, &drv);
                                            }
                                        });
                                    }
                                }

                                SettingsTab::CustomGames => {
                                    ui.label("Add a Custom Game / App:");
                                    ui.horizontal(|ui| {
                                        ui.label("Name:");
                                        ui.text_edit_singleline(&mut self.new_game_name);
                                        ui.label("Version:");
                                        ui.text_edit_singleline(&mut self.new_game_version);
                                    });

                                    ui.horizontal(|ui| {
                                        ui.label("Folder:");
                                        ui.text_edit_singleline(&mut self.new_game_folder);
                                        if ui.button("Browse Folder...").clicked() {
                                            if let Some(folder) = rfd::FileDialog::new().pick_folder() {
                                                self.new_game_folder =
                                                    folder.to_string_lossy().to_string();
                                            }
                                        }
                                    });

                                    ui.horizontal(|ui| {
                                        ui.label("Executable:");
                                        ui.text_edit_singleline(&mut self.new_game_exe);
                                        if ui.button("Browse .exe...").clicked() {
                                            if let Some(file) = rfd::FileDialog::new()
                                                .add_filter("Executable", &["exe"])
                                                .pick_file()
                                            {
                                                self.new_game_exe =
                                                    file.to_string_lossy().to_string();
                                                if self.new_game_folder.is_empty() {
                                                    if let Some(parent) = file.parent() {
                                                        self.new_game_folder =
                                                            parent.to_string_lossy().to_string();
                                                    }
                                                }
                                            }
                                        }
                                    });

                                    if ui.add(self.play_button("Add Custom Game")).clicked() {
                                        if !self.new_game_name.trim().is_empty()
                                            && !self.new_game_exe.trim().is_empty()
                                        {
                                            let slug = self
                                                .new_game_name
                                                .trim()
                                                .to_lowercase()
                                                .replace(' ', "_");
                                            let folder = if self.new_game_folder.trim().is_empty() {
                                                Path::new(&self.new_game_exe)
                                                    .parent()
                                                    .map(|p| p.to_string_lossy().to_string())
                                                    .unwrap_or_default()
                                            } else {
                                                self.new_game_folder.trim().to_string()
                                            };

                                            self.config.custom_games.push(CustomGameEntry {
                                                id: format!("custom_{}", slug),
                                                name: self.new_game_name.trim().to_string(),
                                                version: if self.new_game_version.trim().is_empty() {
                                                    "1.0.0".to_string()
                                                } else {
                                                    self.new_game_version.trim().to_string()
                                                },
                                                folder_path: folder,
                                                executable_path: self.new_game_exe.trim().to_string(),
                                                args: Vec::new(),
                                            });
                                            self.config.save();
                                            self.new_game_name.clear();
                                            self.new_game_exe.clear();
                                            self.status_msg = "Added custom game".to_string();
                                        }
                                    }

                                    if !self.config.custom_games.is_empty() {
                                        ui.add_space(10.0);
                                        ui.separator();
                                        ui.label("Configured Custom Games:");
                                        let mut remove_idx = None;
                                        for (i, cg) in self.config.custom_games.iter().enumerate() {
                                            ui.horizontal(|ui| {
                                                ui.label(format!(
                                                    "{} ({})",
                                                    cg.name, cg.executable_path
                                                ));
                                                if ui.add(self.kill_button("Remove")).clicked() {
                                                    remove_idx = Some(i);
                                                }
                                            });
                                        }
                                        if let Some(i) = remove_idx {
                                            self.config.custom_games.remove(i);
                                            self.config.save();
                                        }
                                    }
                                }

                                SettingsTab::SystemInfo => {
                                    ui.label(format!("CPU: {}", self.specs.cpu_summary));
                                    ui.label(format!("GPU: {}", self.specs.gpu_summary));
                                    ui.label(format!("RAM: {}", self.specs.ram_summary));
                                    ui.label(format!("Network: {}", self.specs.network.summary));
                                    ui.label(format!("Date & Time: {}", self.clock_text));
                                    ui.add_space(6.0);
                                    ui.label("Storage:");
                                    for line in &self.specs.storage_lines {
                                        ui.label(format!("  • {}", line));
                                    }
                                    ui.add_space(6.0);
                                    let bat = if self.specs.battery.has_battery {
                                        format!(
                                            "{}% ({})",
                                            self.specs.battery.percent.unwrap_or(0),
                                            if self.specs.battery.charging {
                                                "Charging / AC"
                                            } else {
                                                "On Battery"
                                            }
                                        )
                                    } else {
                                        "No battery / AC Power".to_string()
                                    };
                                    ui.label(format!("Battery Status: {}", bat));

                                    let mut pads = Vec::new();
                                    if let Some(g) = &self.gilrs {
                                        for (_id, gp) in g.gamepads() {
                                            pads.push(gp.name().to_string());
                                        }
                                    }
                                    let inputs_str = if pads.is_empty() {
                                        "Keyboard & Mouse".to_string()
                                    } else {
                                        format!("Keyboard & Mouse, Gamepad ({})", pads.join(", "))
                                    };
                                    ui.label(format!("Input Methods: {}", inputs_str));
                                }

                                SettingsTab::Parental => {
                                    if !self.config.parental_enabled {
                                        ui.label("Set a 4-digit PIN to enable Parental Controls:");
                                        ui.horizontal(|ui| {
                                            ui.add(
                                                egui::TextEdit::singleline(&mut self.pin_input)
                                                    .password(true)
                                                    .hint_text("4-digit PIN"),
                                            );
                                            if ui.add(self.play_button("Enable")).clicked() {
                                                if self.pin_input.len() == 4
                                                    && self
                                                        .pin_input
                                                        .chars()
                                                        .all(|c| c.is_ascii_digit())
                                                {
                                                    self.config.parental_pin = self.pin_input.clone();
                                                    self.config.parental_enabled = true;
                                                    self.parental_unlocked = true;
                                                    self.pin_input.clear();
                                                    self.pin_error.clear();
                                                    self.config.save();
                                                } else {
                                                    self.pin_error = "PIN must be 4 digits.".to_string();
                                                }
                                            }
                                        });
                                        if !self.pin_error.is_empty() {
                                            ui.colored_label(egui::Color32::LIGHT_RED, &self.pin_error);
                                        }
                                    } else if !self.parental_unlocked {
                                        ui.label("Parental Controls are locked. Enter 4-digit PIN:");
                                        ui.horizontal(|ui| {
                                            ui.add(
                                                egui::TextEdit::singleline(&mut self.pin_input)
                                                    .password(true)
                                                    .hint_text("Enter PIN"),
                                            );
                                            if ui.add(self.play_button("Unlock")).clicked() {
                                                if self.pin_input == self.config.parental_pin {
                                                    self.parental_unlocked = true;
                                                    self.pin_input.clear();
                                                    self.pin_error.clear();
                                                } else {
                                                    self.pin_error = "Incorrect PIN.".to_string();
                                                }
                                            }
                                        });
                                        if !self.pin_error.is_empty() {
                                            ui.colored_label(egui::Color32::LIGHT_RED, &self.pin_error);
                                        }
                                    } else {
                                        if ui
                                            .checkbox(
                                                &mut self.config.school_time,
                                                "School Time (Block all games)",
                                            )
                                            .changed()
                                        {
                                            self.config.save();
                                        }
                                        if ui
                                            .checkbox(
                                                &mut self.config.screen_time_enabled,
                                                "Enable Daily Screen Time Limit",
                                            )
                                            .changed()
                                        {
                                            self.config.save();
                                        }
                                        ui.horizontal(|ui| {
                                            ui.label("Daily Limit (minutes):");
                                            if ui
                                                .add(
                                                    egui::DragValue::new(
                                                        &mut self.config.screen_time_limit_mins,
                                                    )
                                                    .range(5..=720),
                                                )
                                                .changed()
                                            {
                                                self.config.save();
                                            }
                                        });

                                        ui.add_space(8.0);
                                        ui.label("Block Individual Games:");
                                        let games_snapshot = games.clone();
                                        for g in games_snapshot {
                                            let cfg = self.game_cfg(&g.id);
                                            if ui
                                                .checkbox(
                                                    &mut cfg.blocked_by_parent,
                                                    format!("Block {}", g.name),
                                                )
                                                .changed()
                                            {
                                                self.config.save();
                                            }
                                        }

                                        ui.add_space(12.0);
                                        ui.horizontal(|ui| {
                                            if ui.button("Lock Controls").clicked() {
                                                self.parental_unlocked = false;
                                            }
                                            if ui
                                                .add(self.kill_button("Disable Parental Controls"))
                                                .clicked()
                                            {
                                                self.config.parental_enabled = false;
                                                self.config.school_time = false;
                                                self.parental_unlocked = false;
                                                self.config.save();
                                            }
                                        });
                                    }
                                }
                            }
                        });
                    });
                }
            });
    }
}

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions::default();
    eframe::run_native(
        "Jstoker Studios Launcher",
        options,
        Box::new(|_cc| Ok(Box::new(LauncherApp::new()))),
    )
}