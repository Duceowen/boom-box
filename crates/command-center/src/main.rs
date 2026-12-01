// Boom-Box Command Center — first working dashboard build.

use std::collections::VecDeque;
use std::process::Command;
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Duration;

use eframe::egui::{self, Color32, Pos2, Vec2};
use serde::Deserialize;

const HISTORY: usize = 180;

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
    let output = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .output()
        .map_err(|err| format!("could not start PowerShell: {err}"))?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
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
$gpuUtil = if ($gpuSample) { ($gpuSample.CounterSamples | Measure-Object -Property CookedValue -Sum).Sum } else { 0 }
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
    match powershell(script) {
        Ok(text) => serde_json::from_str(&text).unwrap_or_default(),
        Err(_) => Metrics::default(),
    }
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
    fn new() -> Self {
        let (tx, rx) = mpsc::channel();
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

        egui::TopBottomPanel::top("cc-top").show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.heading("Boom-Box Command Center");
                ui.separator();
                for profile in [Profile::Auto, Profile::Gaming, Profile::Elite, Profile::Webgame, Profile::System] {
                    if ui.selectable_value(&mut self.profile, profile, profile.label()).clicked() {
                        self.profile = profile;
                    }
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(format!("{}  •  Profile: {}", self.metrics.updated, self.effective_profile().label()));
                });
            });
        });

        egui::CentralPanel::default().show(ctx, |ui| {
            let profile = self.effective_profile();
            ui.horizontal_wrapped(|ui| {
                metric_card(ui, "CPU", &format!("{:.0}%", self.metrics.cpu), &self.metrics.cpu_name, Color32::from_rgb(88, 214, 141));
                metric_card(ui, "GPU", &format!("{:.0}%", self.metrics.gpu_util), &self.metrics.gpu_name, Color32::from_rgb(124, 156, 255));
                metric_card(ui, "RAM", &format!("{:.1} / {:.0} GB", self.metrics.ram_used_gb, self.metrics.ram_total_gb), "system memory", Color32::from_rgb(240, 184, 92));
                metric_card(ui, "DISK C", &format!("{:.0} GB free", self.metrics.disk_free_gb), &format!("of {:.0} GB", self.metrics.disk_total_gb), Color32::from_rgb(200, 140, 255));
                metric_card(ui, "NET", &format!("{:.1} Mb/s", self.metrics.net_mbps), "total interface traffic", Color32::from_rgb(110, 220, 220));
            });

            ui.add_space(10.0);
            ui.horizontal(|ui| {
                let graph_w = ui.available_width() / 2.0 - 8.0;
                graph(ui, "CPU history %", &self.cpu_history, 100.0, graph_w, Color32::from_rgb(88, 214, 141));
                ui.add_space(8.0);
                graph(ui, "GPU history %", &self.gpu_history, 100.0, graph_w, Color32::from_rgb(124, 156, 255));
            });
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let graph_w = ui.available_width() / 2.0 - 8.0;
                graph(ui, "RAM history GB", &self.ram_history, self.metrics.ram_total_gb.max(1.0), graph_w, Color32::from_rgb(240, 184, 92));
                ui.add_space(8.0);
                graph(ui, "Network history Mb/s", &self.net_history, self.metrics.net_mbps.max(1.0) * 1.5, graph_w, Color32::from_rgb(110, 220, 220));
            });

            ui.add_space(10.0);
            match profile {
                Profile::Elite => elite_panel(ui, &self.metrics),
                Profile::Gaming => gaming_panel(ui, &self.metrics),
                Profile::Webgame => webgame_panel(ui, &self.metrics),
                Profile::System => system_panel(ui, &self.metrics),
                Profile::Auto => {
                    if self.metrics.elite_running {
                        elite_panel(ui, &self.metrics);
                    } else {
                        gaming_panel(ui, &self.metrics);
                    }
                }
            }
        });

        ctx.request_repaint_after(Duration::from_millis(500));
    }
}

fn metric_card(ui: &mut egui::Ui, title: &str, value: &str, sub: &str, color: Color32) {
    egui::Frame::new()
        .fill(Color32::from_rgb(24, 28, 36))
        .corner_radius(egui::CornerRadius::same(10))
        .inner_margin(12.0)
        .show(ui, |ui| {
            ui.set_min_width(170.0);
            ui.label(egui::RichText::new(title).size(11.0).strong().color(color));
            ui.label(egui::RichText::new(value).size(22.0).strong());
            ui.label(egui::RichText::new(sub).size(11.0).color(Color32::from_rgb(150, 158, 175)));
        });
}

fn graph(ui: &mut egui::Ui, title: &str, values: &VecDeque<f32>, max: f32, width: f32, color: Color32) {
    ui.vertical(|ui| {
        ui.label(egui::RichText::new(title).size(11.0).color(Color32::from_rgb(150, 158, 175)));
        let (rect, _) = ui.allocate_exact_size(Vec2::new(width.max(120.0), 74.0), egui::Sense::hover());
        ui.painter().rect_filled(rect, egui::CornerRadius::same(6), Color32::from_rgb(18, 22, 30));
        if values.len() < 2 {
            return;
        }
        let step = rect.width() / (HISTORY as f32 - 1.0);
        let points: Vec<Pos2> = values
            .iter()
            .enumerate()
            .map(|(i, value)| {
                let x = rect.left() + i as f32 * step;
                let normalized = (*value / max.max(0.001)).clamp(0.0, 1.0);
                Pos2::new(x, rect.bottom() - rect.height() * normalized)
            })
            .collect();
        ui.painter().add(egui::Shape::line(points, egui::Stroke::new(2.0_f32, color)));
    });
}

fn panel(ui: &mut egui::Ui, title: &str, body: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new()
        .fill(Color32::from_rgb(24, 28, 36))
        .corner_radius(egui::CornerRadius::same(10))
        .inner_margin(12.0)
        .show(ui, |ui| {
            ui.label(egui::RichText::new(title).size(14.0).strong());
            body(ui);
        });
}

fn elite_panel(ui: &mut egui::Ui, metrics: &Metrics) {
    panel(ui, "Elite Dangerous", |ui| {
        ui.label(if metrics.elite_running { "Running" } else { "Not running" });
        ui.label(format!("System: {}", if metrics.elite_system.is_empty() { "unknown" } else { &metrics.elite_system }));
        ui.label(format!("Ship: {}", if metrics.elite_ship.is_empty() { "unknown" } else { &metrics.elite_ship }));
    });
}

fn gaming_panel(ui: &mut egui::Ui, metrics: &Metrics) {
    panel(ui, "Gaming", |ui| {
        ui.label(format!("GPU: {} @ {:.0}%", metrics.gpu_name, metrics.gpu_util));
        ui.label(format!("CPU: {:.0}%", metrics.cpu));
        ui.label("FPS/frame-time source can be added next.");
    });
}

fn webgame_panel(ui: &mut egui::Ui, metrics: &Metrics) {
    panel(ui, "Webgames", |ui| {
        ui.label(format!("Commit: {:.1} GB", metrics.commit_gb));
        ui.label(format!("RAM: {:.1} / {:.0} GB", metrics.ram_used_gb, metrics.ram_total_gb));
        ui.label("Browser acceleration and memory pressure are the key signals here.");
    });
}

fn system_panel(ui: &mut egui::Ui, metrics: &Metrics) {
    panel(ui, "System", |ui| {
        ui.label(&metrics.cpu_name);
        ui.label(&metrics.gpu_name);
        ui.label(format!("VRAM reported: {:.1} GB", metrics.gpu_vram_gb));
    });
}

fn main() -> eframe::Result<()> {
    let monitors = detect_monitors();
    let smallest = monitors.iter().min_by_key(|monitor| monitor.width * monitor.height);
    let mut options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Boom-Box Command Center")
            .with_inner_size([1000.0, 760.0])
            .with_min_inner_size([720.0, 520.0]),
        ..Default::default()
    };
    if let Some(monitor) = smallest {
        options.viewport = options
            .viewport
            .with_position(Pos2::new(monitor.x as f32 + 16.0, monitor.y as f32 + 16.0));
    }
    eframe::run_native(
        "Boom-Box Command Center",
        options,
        Box::new(|_cc| Ok(Box::new(App::new()))),
    )
}
