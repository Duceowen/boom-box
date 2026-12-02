// Boom-Box Command Center — first working dashboard build.

use std::collections::VecDeque;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::process::Command;
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Duration;

use eframe::egui::{self, Color32, Pos2, Rect, Vec2};
use serde::Deserialize;

const HISTORY: usize = 180;

const GREEN: Color32 = Color32::from_rgb(57, 255, 20);
const CYAN: Color32 = Color32::from_rgb(0, 229, 255);
const PURPLE: Color32 = Color32::from_rgb(123, 92, 255);
const AMBER: Color32 = Color32::from_rgb(255, 176, 0);
const RED: Color32 = Color32::from_rgb(255, 51, 85);
const MUTED: Color32 = Color32::from_rgb(120, 140, 150);
const BG: Color32 = Color32::from_rgb(4, 8, 10);
const PANEL: Color32 = Color32::from_rgb(8, 16, 20);
const GRID: Color32 = Color32::from_rgb(22, 44, 48);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Profile {
    Auto,
    Gaming,
    Elite,
    Webgame,
    System,
}

impl Profile {
    fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::Gaming => "Gaming",
            Self::Elite => "Elite",
            Self::Webgame => "Webgame",
            Self::System => "System",
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct Metrics {
    updated: String,
    cpu: f32,
    cpu_name: String,
    ram_used_gb: f32,
    ram_total_gb: f32,
    commit_gb: f32,
    commit_limit_gb: f32,
    disk_free_gb: f32,
    disk_total_gb: f32,
    gpu_util: f32,
    gpu_name: String,
    gpu_vram_gb: f32,
    gpu_temp: f32,
    gpu_hotspot: f32,
    gpu_power: f32,
    gpu_clock: f32,
    gpu_fan: f32,
    cpu_temp: f32,
    net_mbps: f32,
    elite_running: bool,
    elite_system: String,
    elite_ship: String,
    ssss_running: bool,
    sidetone_peak: f32,
    aec_lag: u32,
    aec_frozen: bool,
}

#[allow(dead_code)]
#[derive(Clone, Deserialize)]
struct Monitor {
    #[serde(rename = "DeviceName")]
    device_name: String,
    #[serde(rename = "Primary")]
    primary: bool,
    #[serde(rename = "X")]
    x: i32,
    #[serde(rename = "Y")]
    y: i32,
    #[serde(rename = "Width")]
    width: i32,
    #[serde(rename = "Height")]
    height: i32,
}

fn powershell(script: &str) -> Result<String, String> {
    let mut command = Command::new("powershell");
    command.args(["-NoProfile", "-NonInteractive", "-Command", script]);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW - keep the collector invisible
    let output = command.output()
        .map_err(|err| format!("could not start PowerShell: {err}"))?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

#[cfg(windows)]
#[derive(Clone, Copy, Debug, Default)]
struct HwinfoData {
    gpu_temp: f32,
    gpu_hotspot: f32,
    gpu_power: f32,
    gpu_clock: f32,
    gpu_fan: f32,
    cpu_temp: f32,
}

#[cfg(windows)]
#[repr(C, packed)]
struct HwinfoHeader {
    signature: u32,
    version: u32,
    revision: u32,
    poll_time: i64,
    sensor_offset: u32,
    sensor_size: u32,
    sensor_count: u32,
    reading_offset: u32,
    reading_size: u32,
    reading_count: u32,
    polling_period: u32,
}

#[cfg(windows)]
#[repr(C, packed)]
struct HwinfoSensor {
    sensor_id: u32,
    sensor_instance: u32,
    name_orig: [i8; 128],
    name_user: [i8; 128],
    utf_name_user: [u8; 128],
}

#[cfg(windows)]
#[repr(C, packed)]
struct HwinfoReading {
    reading_type: i32,
    sensor_index: u32,
    reading_id: u32,
    label_orig: [i8; 128],
    label_user: [i8; 128],
    unit: [i8; 16],
    value: f64,
    value_min: f64,
    value_max: f64,
    value_avg: f64,
    utf_label_user: [u8; 128],
    utf_unit: [u8; 16],
}

#[cfg(windows)]
fn c_string(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|byte| *byte == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).trim().to_string()
}

#[cfg(windows)]
fn read_hwinfo() -> Option<HwinfoData> {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::Memory::{
        MapViewOfFile, OpenFileMappingW, UnmapViewOfFile, FILE_MAP_READ,
    };

    let name: Vec<u16> = "Global\\HWiNFO_SENS_SM2\0".encode_utf16().collect();
    let handle: HANDLE = unsafe { OpenFileMappingW(FILE_MAP_READ.0, false, PCWSTR(name.as_ptr())) }
        .ok()?;
    let view = unsafe { MapViewOfFile(handle, FILE_MAP_READ, 0, 0, 0) };
    if view.Value.is_null() {
        unsafe { windows::Win32::Foundation::CloseHandle(handle) }.ok();
        return None;
    }

    let base = view.Value as *const u8;
    let mut out = HwinfoData::default();
    unsafe {
        let header = &*(base as *const HwinfoHeader);
        if header.signature.to_le_bytes() != *b"HWiS" || header.sensor_count == 0 || header.reading_count == 0 {
            let _ = UnmapViewOfFile(view);
            let _ = windows::Win32::Foundation::CloseHandle(handle);
            return None;
        }
        let sensor_count = (header.sensor_count as usize).min(4096);
        let reading_count = (header.reading_count as usize).min(16384);
        let mut sensor_names = Vec::with_capacity(sensor_count);
        for index in 0..sensor_count {
            let sensor = &*((base.add(header.sensor_offset as usize))
                .add(index * header.sensor_size as usize) as *const HwinfoSensor);
            let label = if header.version >= 2 {
                c_string(&sensor.utf_name_user)
            } else {
                let bytes: Vec<u8> = sensor.name_user.iter().map(|b| *b as u8).collect();
                c_string(&bytes)
            };
            sensor_names.push(label);
        }

        for index in 0..reading_count {
            let reading = &*((base.add(header.reading_offset as usize))
                .add(index * header.reading_size as usize) as *const HwinfoReading);
            let label = if header.version >= 2 {
                c_string(&reading.utf_label_user)
            } else {
                let bytes: Vec<u8> = reading.label_user.iter().map(|b| *b as u8).collect();
                c_string(&bytes)
            };
            let sensor = sensor_names
                .get(reading.sensor_index as usize)
                .cloned()
                .unwrap_or_default();
            let lower = label.to_ascii_lowercase();
            let sensor_lower = sensor.to_ascii_lowercase();
            let is_gpu = sensor_lower.contains("radeon rx 9070")
                || sensor_lower.contains("amd radeon")
                || lower.contains("gpu");
            let value = reading.value as f32;
            if is_gpu && lower.contains("hot") && out.gpu_hotspot == 0.0 {
                out.gpu_hotspot = value;
            } else if is_gpu && lower.contains("temperature") && lower.contains("gpu") && out.gpu_temp == 0.0 {
                out.gpu_temp = value;
            } else if is_gpu && lower.contains("temperature") && out.gpu_temp == 0.0 {
                out.gpu_temp = value;
            } else if is_gpu && lower.contains("power") && out.gpu_power == 0.0 {
                out.gpu_power = value;
            } else if is_gpu && lower.contains("clock") && out.gpu_clock == 0.0 {
                out.gpu_clock = value;
            } else if is_gpu && lower.contains("fan") && out.gpu_fan == 0.0 {
                out.gpu_fan = value;
            } else if !is_gpu && (lower.contains("tctl") || lower.contains("cpu package") || lower.contains("cpu temperature")) && out.cpu_temp == 0.0 {
                out.cpu_temp = value;
            }
        }
        let _ = UnmapViewOfFile(view);
        let _ = windows::Win32::Foundation::CloseHandle(handle);
    }
    Some(out)
}

#[cfg(not(windows))]
fn read_hwinfo() -> Option<HwinfoData> {
    None
}

#[cfg(not(windows))]
#[derive(Clone, Copy, Debug, Default)]
struct HwinfoData {
    gpu_temp: f32,
    gpu_hotspot: f32,
    gpu_power: f32,
    gpu_clock: f32,
    gpu_fan: f32,
    cpu_temp: f32,
}

fn detect_monitors() -> Vec<Monitor> {
    let script = r#"
Add-Type -AssemblyName System.Windows.Forms
$out = @()
foreach ($screen in [System.Windows.Forms.Screen]::AllScreens) {
  $b = $screen.Bounds
  $out += [pscustomobject]@{
    DeviceName = $screen.DeviceName
    Primary = [bool]$screen.Primary
    X = [int]$b.X
    Y = [int]$b.Y
    Width = [int]$b.Width
    Height = [int]$b.Height
  }
}
$out | ConvertTo-Json -Compress -Depth 4
"#;
    let text = powershell(script).unwrap_or_default();
    serde_json::from_str(&text).unwrap_or_default()
}

#[derive(Clone, Copy, Debug)]
struct WindowRect {
    width: i32,
}

#[cfg(windows)]
fn edmc_window(target: Option<(i32, i32)>) -> Option<WindowRect> {
    let move_script = match target {
        Some((x, y)) => format!(
            "[void][Win32.EDMC]::ShowWindow($p.MainWindowHandle,9)\n[void][Win32.EDMC]::MoveWindow($p.MainWindowHandle,{x},{y},($r.Right-$r.Left),($r.Bottom-$r.Top),$true)\nStart-Sleep -Milliseconds 400\n",
            x = x,
            y = y
        ),
        None => String::new(),
    };
    let script = r#"
$ErrorActionPreference = 'SilentlyContinue'
Add-Type -Namespace Win32 -Name EDMC -MemberDefinition @'
[DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
[DllImport("user32.dll")] public static extern bool MoveWindow(IntPtr h,int x,int y,int w,int height,bool repaint);
[DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr h,int cmd);
[StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left,Top,Right,Bottom; }
'@
$p = Get-Process -Name EDMarketConnector -ErrorAction SilentlyContinue | Where-Object { $_.MainWindowHandle -ne 0 } | Select-Object -First 1
if (-not $p) { ''; exit }
$r = New-Object Win32.EDMC+RECT
[void][Win32.EDMC]::GetWindowRect($p.MainWindowHandle, [ref]$r)
__MOVE__
$r2 = New-Object Win32.EDMC+RECT
[void][Win32.EDMC]::GetWindowRect($p.MainWindowHandle, [ref]$r2)
"$($r2.Left) $($r2.Top) $($r2.Right-$r2.Left) $($r2.Bottom-$r2.Top)"
"#
    .replace("__MOVE__", &move_script);
    let text = powershell(&script).ok()?;
    let parts: Vec<&str> = text.split_whitespace().collect();
    if parts.len() < 4 {
        return None;
    }
    Some(WindowRect {
        width: parts[2].parse().ok()?,
    })
}

#[cfg(not(windows))]
fn edmc_window(_target: Option<(i32, i32)>) -> Option<WindowRect> {
    None
}

#[cfg(windows)]
fn move_own_window(x: i32, y: i32) {
    let script = r#"
$ErrorActionPreference = 'SilentlyContinue'
Add-Type -Namespace Win32 -Name SELF -MemberDefinition @'
[DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
[DllImport("user32.dll")] public static extern bool MoveWindow(IntPtr h,int x,int y,int w,int height,bool repaint);
[StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left,Top,Right,Bottom; }
'@
$p = Get-Process -Id __PID__
if ($p -and $p.MainWindowHandle -ne 0) {
  $r = New-Object Win32.SELF+RECT
  [void][Win32.SELF]::GetWindowRect($p.MainWindowHandle, [ref]$r)
  [void][Win32.SELF]::MoveWindow($p.MainWindowHandle,__X__,__Y__,($r.Right-$r.Left),($r.Bottom-$r.Top),$true)
}
"#
    .replace("__PID__", &std::process::id().to_string())
    .replace("__X__", &x.to_string())
    .replace("__Y__", &y.to_string());
    let _ = powershell(&script);
}

#[cfg(not(windows))]
fn move_own_window(_x: i32, _y: i32) {}

fn collect_metrics() -> Metrics {
    let script = r#"
$ErrorActionPreference = 'SilentlyContinue'
function Num($v, $default = 0) {
  if ($null -eq $v) { return $default }
  try { return [double]$v } catch { return $default }
}
$cpuSample = Get-Counter '\Processor(_Total)\% Processor Time' -SampleInterval 1 -MaxSamples 2 -ErrorAction SilentlyContinue | Select-Object -Last 1
$cpu = if ($cpuSample) { ($cpuSample.CounterSamples | Measure-Object -Property CookedValue -Sum).Sum } else { 0 }
$gpuSample = Get-Counter '\GPU Engine(*)\Utilization Percentage' -SampleInterval 1 -MaxSamples 2 -ErrorAction SilentlyContinue | Select-Object -Last 1
$gpuUtil = if ($gpuSample) { ($gpuSample.CounterSamples | Measure-Object -Property CookedValue -Maximum).Maximum } else { 0 }
if ($null -eq $gpuUtil) { $gpuUtil = 0 }
$gpuUtil = [Math]::Min(100, [Math]::Max(0, $gpuUtil))
$netSample = Get-Counter '\Network Interface(*)\Bytes Total/sec' -SampleInterval 1 -MaxSamples 2 -ErrorAction SilentlyContinue | Select-Object -Last 1
$netBytes = if ($netSample) { ($netSample.CounterSamples | Measure-Object -Property CookedValue -Sum).Sum } else { 0 }
$os = Get-CimInstance Win32_OperatingSystem
$cpuInfo = Get-CimInstance Win32_Processor | Select-Object -First 1
$gpu = Get-CimInstance Win32_VideoController | Where-Object { $_.Name -match 'Radeon RX 9070' } | Select-Object -First 1
$disk = Get-PSDrive C
$ramTotal = Num $os.TotalVisibleMemorySize 1
$ramFree = Num $os.FreePhysicalMemory 0
$ramUsed = [Math]::Max(0, $ramTotal - $ramFree)
$elite = Get-Process EliteDangerous64 -ErrorAction SilentlyContinue
$ssss = Get-Process 'boom-box*' -ErrorAction SilentlyContinue
$system = ''
$ship = ''
$journalDir = Join-Path $env:USERPROFILE 'Saved Games\Frontier Developments\Elite Dangerous'
$journal = Get-ChildItem -LiteralPath $journalDir -Filter 'Journal*.log' -ErrorAction SilentlyContinue | Sort-Object LastWriteTime -Descending | Select-Object -First 1
if ($journal) {
  $lines = Get-Content -LiteralPath $journal.FullName -Tail 400 -ErrorAction SilentlyContinue
  foreach ($line in $lines) {
    if ($line -match '"event":"(?:FSDJump|Location)"' -and $line -match '"StarSystem":"([^"]+)"') { $system = $Matches[1] }
    if ($line -match '"event":"LoadGame"' -and $line -match '"Ship":"([^"]+)"') { $ship = $Matches[1] }
  }
}
$sidetonePeak = 0
$aecLag = 0
$aecFrozen = $false
$logPath = Join-Path $env:LOCALAPPDATA 'Boom-Box\logs\boombox.log'
$metricLine = Get-Content -LiteralPath $logPath -Tail 200 -ErrorAction SilentlyContinue | Where-Object { $_ -match 'render-metrics' } | Select-Object -Last 1
if ($metricLine -and $metricLine -match 'side=([0-9.]+)') { $sidetonePeak = Num $Matches[1] }
if ($metricLine -and $metricLine -match 'aec_lag=([0-9]+)') { $aecLag = Num $Matches[1] }
if ($metricLine -and $metricLine -match 'aec_frozen=True') { $aecFrozen = $true }
[pscustomobject]@{
  updated = (Get-Date -Format 'HH:mm:ss')
  cpu = [Math]::Round($cpu, 1)
  cpu_name = [string]$cpuInfo.Name
  ram_used_gb = [Math]::Round($ramUsed / 1048576, 1)
  ram_total_gb = [Math]::Round($ramTotal / 1048576, 1)
  commit_gb = 0
  commit_limit_gb = 0
  disk_free_gb = [Math]::Round($disk.Free / 1GB, 1)
  disk_total_gb = [Math]::Round(($disk.Used + $disk.Free) / 1GB, 1)
  gpu_util = [Math]::Round($gpuUtil, 1)
  gpu_name = [string]$gpu.Name
  gpu_vram_gb = [Math]::Round((Num $gpu.AdapterRAM 0) / 1GB, 1)
  net_mbps = [Math]::Round(($netBytes * 8 / 1MB), 1)
  elite_running = [bool]$elite
  elite_system = $system
  elite_ship = $ship
  ssss_running = [bool]$ssss
  sidetone_peak = [Math]::Round($sidetonePeak, 4)
  aec_lag = [int]$aecLag
  aec_frozen = [bool]$aecFrozen
} | ConvertTo-Json -Compress -Depth 4
"#;
    let mut metrics = match powershell(script) {
        Ok(text) => serde_json::from_str(&text).unwrap_or_default(),
        Err(_) => Metrics::default(),
    };
    if let Some(hwinfo) = read_hwinfo() {
        if hwinfo.gpu_temp > 0.0 {
            metrics.gpu_temp = hwinfo.gpu_temp;
        }
        if hwinfo.gpu_hotspot > 0.0 {
            metrics.gpu_hotspot = hwinfo.gpu_hotspot;
        }
        if hwinfo.gpu_power > 0.0 {
            metrics.gpu_power = hwinfo.gpu_power;
        }
        if hwinfo.gpu_clock > 0.0 {
            metrics.gpu_clock = hwinfo.gpu_clock;
        }
        if hwinfo.gpu_fan > 0.0 {
            metrics.gpu_fan = hwinfo.gpu_fan;
        }
        if hwinfo.cpu_temp > 0.0 {
            metrics.cpu_temp = hwinfo.cpu_temp;
        }
    }
    metrics
}

struct App {
    rx: Receiver<Metrics>,
    metrics: Metrics,
    profile: Profile,
    cpu_history: VecDeque<f32>,
    gpu_history: VecDeque<f32>,
    ram_history: VecDeque<f32>,
    net_history: VecDeque<f32>,
}

impl App {
    fn new(edmc_target: Option<(i32, i32)>) -> Self {
        let (tx, rx) = mpsc::channel();
        if let Some(target) = edmc_target {
            thread::spawn(move || {
                for _ in 0..20 {
                    if let Some(window) = edmc_window(Some(target)) {
                        move_own_window(target.0 + window.width.max(430) + 8, target.1);
                        break;
                    }
                    thread::sleep(Duration::from_secs(1));
                }
            });
        }
        thread::spawn(move || loop {
            let metrics = collect_metrics();
            if tx.send(metrics).is_err() {
                break;
            }
            thread::sleep(Duration::from_millis(1000));
        });
        Self {
            rx,
            metrics: Metrics::default(),
            profile: Profile::Auto,
            cpu_history: VecDeque::with_capacity(HISTORY),
            gpu_history: VecDeque::with_capacity(HISTORY),
            ram_history: VecDeque::with_capacity(HISTORY),
            net_history: VecDeque::with_capacity(HISTORY),
        }
    }

    fn push_history(history: &mut VecDeque<f32>, value: f32) {
        if history.len() == HISTORY {
            history.pop_front();
        }
        history.push_back(value);
    }

    fn effective_profile(&self) -> Profile {
        if self.profile == Profile::Auto && self.metrics.elite_running {
            Profile::Elite
        } else {
            self.profile
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        while let Ok(metrics) = self.rx.try_recv() {
            self.metrics = metrics;
            Self::push_history(&mut self.cpu_history, self.metrics.cpu);
            Self::push_history(&mut self.gpu_history, self.metrics.gpu_util);
            Self::push_history(&mut self.ram_history, self.metrics.ram_used_gb);
            Self::push_history(&mut self.net_history, self.metrics.net_mbps);
        }

        egui::TopBottomPanel::top("cc-top")
            .frame(egui::Frame::new().fill(PANEL).inner_margin(egui::Margin::symmetric(10, 6)))
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("SIDEWINDER // COMMAND CENTER").monospace().size(16.0).strong().color(GREEN));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(egui::RichText::new(self.metrics.updated.clone()).monospace().size(14.0).color(CYAN));
                    });
                });
                ui.horizontal_wrapped(|ui| {
                    for profile in [Profile::Auto, Profile::Gaming, Profile::Elite, Profile::Webgame, Profile::System] {
                        let active = self.effective_profile() == profile;
                        let color = if active { GREEN } else { MUTED };
                        if ui.add(egui::Button::new(egui::RichText::new(profile.label().to_uppercase()).monospace().size(12.0).color(color))).clicked() {
                            self.profile = profile;
                        }
                    }
                });
            });

        egui::CentralPanel::default().show(ctx, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                gpu_panel(ui, &self.metrics, &self.gpu_history);
                system_panel(ui, &self.metrics, &self.cpu_history, &self.ram_history, &self.net_history);
                match self.effective_profile() {
                    Profile::Elite => elite_panel(ui, &self.metrics),
                    Profile::Webgame => webgame_panel(ui, &self.metrics),
                    Profile::System => hardware_panel(ui, &self.metrics),
                    _ => audio_panel(ui, &self.metrics),
                }
            });
        });

        ctx.request_repaint_after(Duration::from_millis(500));
    }
}

fn hud_panel(ui: &mut egui::Ui, title: &str, body: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new()
        .fill(PANEL)
        .stroke(egui::Stroke::new(1.0_f32, GRID))
        .corner_radius(egui::CornerRadius::same(2))
        .inner_margin(egui::Margin::same(10))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                let (mark, _) = ui.allocate_exact_size(Vec2::new(4.0, 12.0), egui::Sense::hover());
                ui.painter().rect_filled(mark, egui::CornerRadius::ZERO, GREEN);
                ui.label(egui::RichText::new(title).monospace().size(14.0).strong().color(GREEN));
            });
            ui.add_space(4.0);
            body(ui);
        });
}

fn stat_row(ui: &mut egui::Ui, label: &str, value: &str, color: Color32) {
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new(label).monospace().size(13.0).color(MUTED));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(egui::RichText::new(value).monospace().size(16.0).strong().color(color));
        });
    });
}

fn meter_bar(ui: &mut egui::Ui, value: f32, max: f32, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 8.0), egui::Sense::hover());
    ui.painter().rect_filled(rect, egui::CornerRadius::ZERO, GRID);
    let width = rect.width() * (value / max.max(0.001)).clamp(0.0, 1.0);
    let lit = Rect::from_min_size(rect.min, Vec2::new(width, rect.height()));
    let bar_color = if value / max.max(0.001) > 0.95 { RED } else if value / max.max(0.001) > 0.85 { AMBER } else { color };
    ui.painter().rect_filled(lit, egui::CornerRadius::ZERO, bar_color);
}

fn graph_line(ui: &mut egui::Ui, values: &VecDeque<f32>, max: f32, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 52.0), egui::Sense::hover());
    ui.painter().rect_filled(rect, egui::CornerRadius::ZERO, BG);
    for i in 1..4 {
        let y = rect.top() + rect.height() * i as f32 / 4.0;
        ui.painter().line_segment([Pos2::new(rect.left(), y), Pos2::new(rect.right(), y)], egui::Stroke::new(1.0_f32, GRID));
    }
    if values.len() < 2 { return; }
    let step = rect.width() / (HISTORY as f32 - 1.0);
    let points: Vec<Pos2> = values.iter().enumerate().map(|(i, value)| {
        let normalized = (*value / max.max(0.001)).clamp(0.0, 1.0);
        Pos2::new(rect.left() + i as f32 * step, rect.bottom() - rect.height() * normalized)
    }).collect();
    ui.painter().add(egui::Shape::line(points, egui::Stroke::new(1.5_f32, color)));
}

fn gpu_panel(ui: &mut egui::Ui, metrics: &Metrics, history: &VecDeque<f32>) {
    hud_panel(ui, "GPU // RADEON RX 9070 XT", |ui| {
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(format!("{:.0}", metrics.gpu_util)).monospace().size(42.0).strong().color(GREEN));
            ui.label(egui::RichText::new("%").monospace().size(20.0).color(GREEN));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(egui::RichText::new("CORE LOAD").monospace().size(12.0).color(MUTED));
            });
        });
        meter_bar(ui, metrics.gpu_util, 100.0, GREEN);
        stat_row(ui, "TEMP", &format!("{:.0} C", metrics.gpu_temp), if metrics.gpu_temp > 80.0 { RED } else { CYAN });
        stat_row(ui, "HOT SPOT", &format!("{:.0} C", metrics.gpu_hotspot), if metrics.gpu_hotspot > 95.0 { RED } else { AMBER });
        stat_row(ui, "POWER", &format!("{:.0} W", metrics.gpu_power), PURPLE);
        stat_row(ui, "CLOCK", &format!("{:.0} MHz", metrics.gpu_clock), CYAN);
        stat_row(ui, "FAN", &format!("{:.0} RPM", metrics.gpu_fan), CYAN);
        stat_row(ui, "VRAM", &format!("{:.1} GB", metrics.gpu_vram_gb), PURPLE);
        graph_line(ui, history, 100.0, GREEN);
    });
}

fn system_panel(ui: &mut egui::Ui, metrics: &Metrics, cpu: &VecDeque<f32>, ram: &VecDeque<f32>, net: &VecDeque<f32>) {
    hud_panel(ui, "SYSTEM // TELEMETRY", |ui| {
        stat_row(ui, "CPU", &format!("{:.0}%  {:.0} C", metrics.cpu, metrics.cpu_temp), CYAN);
        meter_bar(ui, metrics.cpu, 100.0, CYAN);
        graph_line(ui, cpu, 100.0, CYAN);
        stat_row(ui, "RAM", &format!("{:.1}/{:.0} GB", metrics.ram_used_gb, metrics.ram_total_gb), AMBER);
        meter_bar(ui, metrics.ram_used_gb, metrics.ram_total_gb.max(1.0), AMBER);
        graph_line(ui, ram, metrics.ram_total_gb.max(1.0), AMBER);
        stat_row(ui, "DISK C", &format!("{:.0} GB FREE", metrics.disk_free_gb), PURPLE);
        stat_row(ui, "NETWORK", &format!("{:.1} Mb/s", metrics.net_mbps), CYAN);
        graph_line(ui, net, metrics.net_mbps.max(1.0) * 1.5, CYAN);
    });
}

fn elite_panel(ui: &mut egui::Ui, metrics: &Metrics) {
    hud_panel(ui, "ELITE DANGEROUS // NAV", |ui| {
        stat_row(ui, "STATUS", if metrics.elite_running { "ACTIVE" } else { "OFFLINE" }, if metrics.elite_running { GREEN } else { MUTED });
        stat_row(ui, "SYSTEM", if metrics.elite_system.is_empty() { "UNKNOWN" } else { &metrics.elite_system }, CYAN);
        stat_row(ui, "SHIP", if metrics.elite_ship.is_empty() { "UNKNOWN" } else { &metrics.elite_ship }, PURPLE);
    });
}

fn audio_panel(ui: &mut egui::Ui, metrics: &Metrics) {
    hud_panel(ui, "SSSS // AUDIO LINK", |ui| {
        stat_row(ui, "ENGINE", if metrics.ssss_running { "ONLINE" } else { "OFFLINE" }, if metrics.ssss_running { GREEN } else { MUTED });
        stat_row(ui, "SIDETONE", &format!("{:.4}", metrics.sidetone_peak), CYAN);
        stat_row(ui, "AEC DELAY", &format!("{} ms", (metrics.aec_lag as f32 / 48.0).round() as u32), PURPLE);
        stat_row(ui, "AEC STATE", if metrics.aec_frozen { "FROZEN" } else { "ADAPTING" }, if metrics.aec_frozen { AMBER } else { GREEN });
    });
}

fn webgame_panel(ui: &mut egui::Ui, metrics: &Metrics) {
    hud_panel(ui, "WEBGAME // MEMORY WATCH", |ui| {
        stat_row(ui, "RAM", &format!("{:.1}/{:.0} GB", metrics.ram_used_gb, metrics.ram_total_gb), AMBER);
        stat_row(ui, "COMMIT", &format!("{:.1} GB", metrics.commit_gb), PURPLE);
        stat_row(ui, "GPU", &format!("{:.0}%", metrics.gpu_util), GREEN);
    });
}

fn hardware_panel(ui: &mut egui::Ui, metrics: &Metrics) {
    hud_panel(ui, "HARDWARE // IDENTITY", |ui| {
        stat_row(ui, "CPU", &metrics.cpu_name, CYAN);
        stat_row(ui, "GPU", &metrics.gpu_name, GREEN);
        stat_row(ui, "VRAM", &format!("{:.1} GB", metrics.gpu_vram_gb), PURPLE);
        stat_row(ui, "HWINFO", if metrics.gpu_temp > 0.0 { "LINKED" } else { "NOT RUNNING" }, if metrics.gpu_temp > 0.0 { GREEN } else { AMBER });
    });
}

fn main() -> eframe::Result<()> {
    let monitors = detect_monitors();
    // Games own the primary ultrawide; Discord owns the smallest monitor.
    // EDMC and Command Center share the largest remaining monitor (the 4K display).
    let target_monitor = monitors
        .iter()
        .filter(|monitor| !monitor.primary)
        .max_by_key(|monitor| monitor.width * monitor.height)
        .or_else(|| monitors.iter().max_by_key(|monitor| monitor.width * monitor.height));
    let edmc = edmc_window(None);
    let mut position = (16, 16);
    let mut edmc_target = None;
    if let Some(monitor) = target_monitor {
        let edmc_x = monitor.x + 16;
        let edmc_y = monitor.y + 16;
        let edmc_width = edmc.map(|window| window.width).unwrap_or(430).max(430);
        position = (edmc_x + edmc_width + 8, edmc_y);
        edmc_target = Some((edmc_x, edmc_y));
    }
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Boom-Box Command Center")
            .with_inner_size([620.0, 880.0])
            .with_min_inner_size([480.0, 680.0])
            .with_position(Pos2::new(position.0 as f32, position.1 as f32)),
        ..Default::default()
    };
    eframe::run_native(
        "Boom-Box Command Center",
        options,
        Box::new(|cc| {
            let mut visuals = cc.egui_ctx.style().visuals.clone();
            visuals.dark_mode = true;
            visuals.panel_fill = PANEL;
            visuals.window_fill = PANEL;
            visuals.faint_bg_color = BG;
            visuals.widgets.noninteractive.bg_fill = BG;
            visuals.widgets.inactive.bg_fill = BG;
            visuals.widgets.hovered.bg_fill = GRID;
            cc.egui_ctx.set_visuals(visuals);
            Ok(Box::new(App::new(edmc_target)))
        }),
    )
}
