// Copyright (C) 2026 BoomBox contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! User-mode Windows mixer.
//!
//! Each program BoomBox is managing is captured with the per-process loopback
//! API (the same one application-audio capture uses). The samples go through
//! the shared mixer and out to the selected headset. No driver is loaded.
//!
//! What this cannot do is invent a new microphone or a new speaker. Those
//! are endpoints, and Windows only creates them from a driver. If the user
//! has already installed one, they can point "Move apps to" and
//! "Virtual microphone" at it. Otherwise the original program may still be
//! heard alongside BoomBox, and the cleaned microphone stays inside BoomBox.

mod policy;
mod vdev;

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use boombox_config::{match_key_for, Config, Pin, RouteTarget, SidetoneSource};
use boombox_dsp::{AcousticEchoCanceller, Biquad, FilterKind, Gate, GateParams, Spectrum};
use boombox_engine::{devices, BlockPeaks, DspParams, LiveApp, Mixer, BLOCK_FRAMES};
use rtrb::{Producer, RingBuffer};
use wasapi::{
    AudioCaptureClient, AudioClient, AudioRenderClient, DeviceEnumerator, Direction, Handle,
    SampleType, StreamMode, WaveFormat,
};

use crate::model::{load_f32, store_f32};
use crate::winplan::{
    cable_capture_for, capture_plan, capture_roots, looks_like_user_cable, park_members, process_tree_members, push_pending, same_adapter,
    CaptureCandidate, ClockBuffer, APP_CUSHION_FRAMES, APP_CUSHION_MAX_FRAMES, APP_CUSHION_MIN_FRAMES,
};
use crate::{AudioDevice, Snapshot};

struct Shared {
    dsp: Mutex<DspParams>,
    pins: Mutex<Vec<Pin>>,
    route_unassigned: AtomicBool,
    silence_apps: AtomicBool,
    make_default: AtomicBool,
    monitor_mic: AtomicBool,
    sidetone_volume: AtomicU32,
    /// Raw sidetone bypasses every voice-cleaning stage.
    sidetone_raw: AtomicBool,
    /// Ambient sidetone cancels headset bleed before monitoring.
    sidetone_ambient: AtomicBool,
    ambient_threshold: AtomicU32,
    ambient_range: AtomicU32,
    force_ignore_echo: AtomicBool,
    playback_id: Mutex<String>,
    comms_playback_id: Mutex<String>,
    sidetone_output: Mutex<String>,
    stream_device: Mutex<String>,
    comms_capture_id: Mutex<String>,
    saved_console: Mutex<String>,
    saved_multimedia: Mutex<String>,
    saved_comms_playback: Mutex<String>,
    saved_comms_capture: Mutex<String>,
    saved_capture: Mutex<String>,
    channel_outputs: Mutex<[String; 4]>,
    park_device: Mutex<String>,
    mic_cable: Mutex<String>,
    output_device: Mutex<String>,
    input_device: Mutex<String>,
    apps: Mutex<Vec<LiveApp>>,
    outputs: Mutex<Vec<AudioDevice>>,
    inputs: Mutex<Vec<AudioDevice>>,
    output_epoch: AtomicU64,
    control_epoch: AtomicU64,
    channel_peak: [AtomicU32; 4],
    channel_in_peak: [AtomicU32; 4],
    channel_post_peak: [AtomicU32; 4],
    mic_peak: AtomicU32,
    mic_rms: AtomicU32,
    mic_in_peak: AtomicU32,
    mic_in_rms: AtomicU32,
    sidetone_peak: AtomicU32,
    sidetone_rms: AtomicU32,
    aec_ref_peak: AtomicU32,
    aec_ref_rms: AtomicU32,
    aec_residual_peak: AtomicU32,
    aec_residual_rms: AtomicU32,
    aec_lag: AtomicU32,
    aec_frozen: AtomicBool,
    mic_spectrum: [AtomicU32; 10],
    sidetone_spectrum: [AtomicU32; 10],
    headphone_peak: AtomicU32,
    status: Mutex<String>,
    target_status: Mutex<String>,
    target_profile: Mutex<Vec<f32>>,
    target_enroll: AtomicBool,
    target_enroll_cancel: AtomicBool,
    target_enrollment: Mutex<Option<Result<Vec<f32>, String>>>,
    enroll_active: AtomicBool,
    enroll_good: AtomicU32,
    enroll_rejected: AtomicU32,
    enroll_elapsed: AtomicU32,
    enroll_peak: AtomicU32,
    warning: Mutex<Option<String>>,
    /// Run Boom-Box's own devices, and how they are doing.
    virtual_devices: AtomicBool,
    virtual_status: Arc<Mutex<String>>,
    game_surround: Arc<AtomicBool>,
}

pub struct Session {
    shared: Arc<Shared>,
    running: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    control_thread: Option<JoinHandle<()>>,
}

impl Session {
    pub fn start(config: &Config) -> Result<Self, String> {
        // Undo damage from a previous instance that was killed instead of
        // closed. This is what makes an app "lose its sound" after BoomBox exits.
        restore_stale_state();
        if !config.windows_virtual_devices {
            let _ = thread::Builder::new()
                .name("boombox-vdev-cleanup".into())
                .spawn(vdev::detach_leftovers);
        }
        let shared = Arc::new(Shared {
            dsp: Mutex::new(DspParams::from_config(config)),
            pins: Mutex::new(config.pins.clone()),
            route_unassigned: AtomicBool::new(config.route_unassigned_to_game),
            silence_apps: AtomicBool::new(config.silence_apps),
            make_default: AtomicBool::new(config.windows_make_default),
            monitor_mic: AtomicBool::new(config.monitor_mic),
            sidetone_volume: AtomicU32::new(store_f32(config.sidetone_volume)),
            sidetone_raw: AtomicBool::new(config.sidetone_source == SidetoneSource::Raw),
            sidetone_ambient: AtomicBool::new(config.sidetone_source == SidetoneSource::Ambient),
            ambient_threshold: AtomicU32::new(store_f32(config.ambient_threshold_db)),
            ambient_range: AtomicU32::new(store_f32(config.ambient_range_db)),
            force_ignore_echo: AtomicBool::new(config.force_ignore_echo),
            playback_id: Mutex::new(config.output_device.clone()),
            comms_playback_id: Mutex::new(String::new()),
            sidetone_output: Mutex::new(String::new()),
            stream_device: Mutex::new(if config.stream_mix { config.stream.windows_device.clone() } else { String::new() }),
            comms_capture_id: Mutex::new(config.input_device.clone()),
            saved_console: Mutex::new(config.saved_console.clone()),
            saved_multimedia: Mutex::new(config.saved_multimedia.clone()),
            saved_comms_playback: Mutex::new(config.saved_comms_playback.clone()),
            saved_comms_capture: Mutex::new(config.saved_comms_capture.clone()),
            saved_capture: Mutex::new(config.saved_capture.clone()),
            channel_outputs: Mutex::new(std::array::from_fn(|index| {
                config.channels[index].output_device.clone()
            })),
            park_device: Mutex::new(config.windows_park_device.clone()),
            mic_cable: Mutex::new(config.windows_mic_cable.clone()),
            output_device: Mutex::new(config.output_device.clone()),
            input_device: Mutex::new(config.input_device.clone()),
            apps: Mutex::new(Vec::new()),
            outputs: Mutex::new(Vec::new()),
            inputs: Mutex::new(Vec::new()),
            output_epoch: AtomicU64::new(1),
            control_epoch: AtomicU64::new(1),
            channel_peak: std::array::from_fn(|_| AtomicU32::new(0)),
            channel_in_peak: std::array::from_fn(|_| AtomicU32::new(0)),
            channel_post_peak: std::array::from_fn(|_| AtomicU32::new(0)),
            mic_peak: AtomicU32::new(0),
            mic_rms: AtomicU32::new(0),
            mic_in_peak: AtomicU32::new(0),
            mic_in_rms: AtomicU32::new(0),
            sidetone_peak: AtomicU32::new(0),
            sidetone_rms: AtomicU32::new(0),
            aec_ref_peak: AtomicU32::new(0),
            aec_ref_rms: AtomicU32::new(0),
            aec_residual_peak: AtomicU32::new(0),
            aec_residual_rms: AtomicU32::new(0),
            aec_lag: AtomicU32::new(0),
            aec_frozen: AtomicBool::new(false),
            mic_spectrum: std::array::from_fn(|_| AtomicU32::new(0)),
            sidetone_spectrum: std::array::from_fn(|_| AtomicU32::new(0)),
            headphone_peak: AtomicU32::new(0),
            status: Mutex::new("Starting the user-mode mixer…".into()),
            target_status: Mutex::new(String::new()),
            target_profile: Mutex::new(config.mic.voice_profile.clone()),
            target_enroll: AtomicBool::new(false),
            target_enroll_cancel: AtomicBool::new(false),
            enroll_active: AtomicBool::new(false),
            enroll_good: AtomicU32::new(0),
            enroll_rejected: AtomicU32::new(0),
            enroll_elapsed: AtomicU32::new(0),
            enroll_peak: AtomicU32::new(0),
            target_enrollment: Mutex::new(None),
            warning: Mutex::new(None),
            virtual_devices: AtomicBool::new(config.windows_virtual_devices),
            virtual_status: Arc::new(Mutex::new(String::new())),
            game_surround: Arc::new(AtomicBool::new(config.windows_game_surround)),
        });
        let running = Arc::new(AtomicBool::new(true));
        let (scan_tx, scan_rx) = mpsc::channel();
        let (retired_tx, retired_rx) = mpsc::channel();
        let thread_shared = Arc::clone(&shared);
        let thread_running = Arc::clone(&running);
        let mut thread = Some(
            thread::Builder::new()
                .name("boombox-windows".into())
                .spawn(move || engine(thread_shared, thread_running, scan_rx, retired_tx))
                .map_err(|err| err.to_string())?,
        );
        let control_shared = Arc::clone(&shared);
        let control_running = Arc::clone(&running);
        let control_thread = match thread::Builder::new()
            .name("boombox-control".into())
            .spawn(move || control_thread(control_shared, control_running, scan_tx, retired_rx))
        {
            Ok(thread) => thread,
            Err(err) => {
                running.store(false, Ordering::Relaxed);
                if let Some(thread) = thread.take() {
                    let _ = thread.join();
                }
                return Err(err.to_string());
            }
        };
        Ok(Self {
            shared,
            running,
            thread,
            control_thread: Some(control_thread),
        })
    }

    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            apps: self
                .shared
                .apps
                .lock()
                .map(|g| g.clone())
                .unwrap_or_default(),
            outputs: self
                .shared
                .outputs
                .lock()
                .map(|g| g.clone())
                .unwrap_or_default(),
            inputs: self
                .shared
                .inputs
                .lock()
                .map(|g| g.clone())
                .unwrap_or_default(),
            channel_peaks: std::array::from_fn(|index| {
                load_f32(self.shared.channel_peak[index].load(Ordering::Relaxed))
            }),
            channel_in_peaks: std::array::from_fn(|i| {
                load_f32(self.shared.channel_in_peak[i].load(Ordering::Relaxed))
            }),
            channel_post_peaks: std::array::from_fn(|i| {
                load_f32(self.shared.channel_post_peak[i].load(Ordering::Relaxed))
            }),
            mic_peak: load_f32(self.shared.mic_peak.load(Ordering::Relaxed)),
            mic_rms: load_f32(self.shared.mic_rms.load(Ordering::Relaxed)),
            mic_in_peak: load_f32(self.shared.mic_in_peak.load(Ordering::Relaxed)),
            mic_in_rms: load_f32(self.shared.mic_in_rms.load(Ordering::Relaxed)),
            sidetone_peak: load_f32(self.shared.sidetone_peak.load(Ordering::Relaxed)),
            sidetone_rms: load_f32(self.shared.sidetone_rms.load(Ordering::Relaxed)),
            aec_ref_peak: load_f32(self.shared.aec_ref_peak.load(Ordering::Relaxed)),
            aec_ref_rms: load_f32(self.shared.aec_ref_rms.load(Ordering::Relaxed)),
            aec_residual_peak: load_f32(self.shared.aec_residual_peak.load(Ordering::Relaxed)),
            aec_residual_rms: load_f32(self.shared.aec_residual_rms.load(Ordering::Relaxed)),
            aec_lag: self.shared.aec_lag.load(Ordering::Relaxed),
            aec_frozen: self.shared.aec_frozen.load(Ordering::Relaxed),
            mic_spectrum: std::array::from_fn(|i| {
                load_f32(self.shared.mic_spectrum[i].load(Ordering::Relaxed))
            }),
            sidetone_spectrum: std::array::from_fn(|i| {
                load_f32(self.shared.sidetone_spectrum[i].load(Ordering::Relaxed))
            }),
            headphone_peak: load_f32(self.shared.headphone_peak.load(Ordering::Relaxed)),
            status: self
                .shared
                .status
                .lock()
                .map(|g| g.clone())
                .unwrap_or_default(),
            target_status: lock_string(&self.shared.target_status),
            enroll_active: self.shared.enroll_active.load(Ordering::Relaxed),
            enroll_good: self.shared.enroll_good.load(Ordering::Relaxed),
            enroll_rejected: self.shared.enroll_rejected.load(Ordering::Relaxed),
            enroll_elapsed_ms: self.shared.enroll_elapsed.load(Ordering::Relaxed),
            enroll_peak: load_f32(self.shared.enroll_peak.load(Ordering::Relaxed)),
            warning: self.shared.warning.lock().ok().and_then(|g| g.clone()),
            saved_console: lock_string(&self.shared.saved_console),
            saved_multimedia: lock_string(&self.shared.saved_multimedia),
            saved_comms_playback: lock_string(&self.shared.saved_comms_playback),
            saved_comms_capture: lock_string(&self.shared.saved_comms_capture),
            saved_capture: lock_string(&self.shared.saved_capture),
            virtual_status: if self.shared.virtual_devices.load(Ordering::Relaxed) {
                lock_string(&self.shared.virtual_status)
            } else {
                String::new()
            },
        }
    }

    pub fn set_dsp(&self, params: DspParams) {
        if let Ok(mut slot) = self.shared.dsp.lock() {
            *slot = params;
        }
        self.shared.control_epoch.fetch_add(1, Ordering::Relaxed);
    }

    pub fn set_target_profile(&self, profile: &[f32]) {
        let mut changed = false;
        if let Ok(mut slot) = self.shared.target_profile.lock() {
            if *slot != profile {
                *slot = profile.to_vec();
                changed = true;
            }
        }
        if changed {
            self.shared.control_epoch.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn start_target_enrollment(&self) {
        if let Ok(mut slot) = self.shared.target_enrollment.lock() {
            *slot = None;
        }
        self.shared.target_enroll.store(true, Ordering::Relaxed);
    }

    pub fn cancel_target_enrollment(&self) {
        self.shared.target_enroll.store(false, Ordering::Relaxed);
        self.shared.target_enroll_cancel.store(true, Ordering::Relaxed);
        if let Ok(mut slot) = self.shared.target_enrollment.lock() {
            *slot = None;
        }
    }

    pub fn take_target_enrollment(&self) -> Option<Result<Vec<f32>, String>> {
        self.shared
            .target_enrollment
            .lock()
            .ok()
            .and_then(|mut slot| slot.take())
    }

    pub fn set_routing(&self, pins: &[Pin], route_unassigned: bool) {
        if let Ok(mut slot) = self.shared.pins.lock() {
            *slot = pins.to_vec();
        }
        self.shared
            .route_unassigned
            .store(route_unassigned, Ordering::Relaxed);
        self.shared.control_epoch.fetch_add(1, Ordering::Relaxed);
    }

    pub fn set_devices(&self, output: &str, input: &str) {
        if let Ok(mut slot) = self.shared.output_device.lock() {
            if *slot != output {
                *slot = output.to_string();
                self.shared.output_epoch.fetch_add(1, Ordering::Relaxed);
            }
        }
        if let Ok(mut slot) = self.shared.input_device.lock() {
            *slot = input.to_string();
        }
        self.shared.control_epoch.fetch_add(1, Ordering::Relaxed);
    }

    pub fn set_host_options(&self, options: &crate::HostOptions) {
        self.shared
            .silence_apps
            .store(options.silence_apps, Ordering::Relaxed);
        self.shared
            .make_default
            .store(options.make_default, Ordering::Relaxed);
        self.shared
            .monitor_mic
            .store(options.monitor_mic, Ordering::Relaxed);
        self.shared
            .sidetone_volume
            .store(store_f32(options.sidetone_volume), Ordering::Relaxed);
        self.shared
            .sidetone_raw
            .store(options.sidetone_source == SidetoneSource::Raw, Ordering::Relaxed);
        self.shared
            .sidetone_ambient
            .store(options.sidetone_source == SidetoneSource::Ambient, Ordering::Relaxed);
        self.shared
            .ambient_threshold
            .store(store_f32(options.ambient_threshold_db), Ordering::Relaxed);
        self.shared
            .ambient_range
            .store(store_f32(options.ambient_range_db), Ordering::Relaxed);
        self.shared
            .force_ignore_echo
            .store(options.force_ignore_echo, Ordering::Relaxed);
        self.shared
            .virtual_devices
            .store(options.virtual_devices, Ordering::Relaxed);
        self.shared
            .game_surround
            .store(options.game_surround, Ordering::Relaxed);
        store_if(&self.shared.mic_cable, &options.mic_cable);
        store_if(&self.shared.park_device, &options.park_device);
        store_if(&self.shared.playback_id, &options.playback_id);
        store_if(&self.shared.comms_playback_id, &options.comms_playback_id);
        store_if(&self.shared.sidetone_output, &options.sidetone_output);
        store_if(&self.shared.stream_device, &options.stream_device);
        store_if(&self.shared.comms_capture_id, &options.comms_capture_id);
        // Empty means "not known yet". Do not wipe a value the engine just sampled.
        store_nonempty(&self.shared.saved_console, &options.saved_console);
        store_nonempty(&self.shared.saved_multimedia, &options.saved_multimedia);
        store_nonempty(
            &self.shared.saved_comms_playback,
            &options.saved_comms_playback,
        );
        store_nonempty(
            &self.shared.saved_comms_capture,
            &options.saved_comms_capture,
        );
        store_nonempty(&self.shared.saved_capture, &options.saved_capture);
        if let Ok(mut slot) = self.shared.channel_outputs.lock() {
            *slot = options.channel_outputs.clone();
        }
        self.shared.control_epoch.fetch_add(1, Ordering::Relaxed);
    }

    pub fn assign(&self, _index: u32, _target: RouteTarget) {
        // The pin list is updated by `set_routing` before this is called.
        // The engine thread reads that list. There is no separate move.
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        log::info!("window closed; restoring program mute, output device, and Windows defaults");
        self.running.store(false, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        if let Some(thread) = self.control_thread.take() {
            let _ = thread.join();
        }
        // Belt and braces: restore anything still on the pending list, then
        // clear it so a clean exit leaves no stale state for the next launch.
        let pending = RESTORE_PIDS
            .lock()
            .map(|list| list.clone())
            .unwrap_or_default();
        for pid in pending {
            let _ = policy::set_session_mute(pid, false);
        }
        clear_restore_state();
        log::info!("audio engine stopped");
    }
}

fn lock_string(slot: &Mutex<String>) -> String {
    slot.lock().map(|g| g.clone()).unwrap_or_default()
}

fn store_if(slot: &Mutex<String>, value: &str) {
    if let Ok(mut guard) = slot.lock() {
        if *guard != value {
            *guard = value.to_string();
        }
    }
}

fn store_nonempty(slot: &Mutex<String>, value: &str) {
    if value.is_empty() {
        return;
    }
    store_if(slot, value);
}

/// PIDs whose raw Windows session we muted. Windows persists render-session
/// mute across restarts, so if BoomBox is killed these apps can be left silent
/// forever. The list is written to disk and replayed on the next launch.
static RESTORE_PIDS: Mutex<Vec<u32>> = Mutex::new(Vec::new());

fn restore_path() -> std::path::PathBuf {
    boombox_config::state_dir().join("restore.txt")
}

fn persist_restore_pids() {
    let text = RESTORE_PIDS
        .lock()
        .map(|list| {
            list.iter()
                .map(|pid| pid.to_string())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    let _ = std::fs::write(restore_path(), text);
}

fn remember_restore_pid(pid: u32) {
    if let Ok(mut list) = RESTORE_PIDS.lock() {
        if !list.contains(&pid) {
            list.push(pid);
            drop(list);
            persist_restore_pids();
        }
    }
}

fn forget_restore_pid(pid: u32) {
    if let Ok(mut list) = RESTORE_PIDS.lock() {
        let before = list.len();
        list.retain(|entry| *entry != pid);
        if list.len() != before {
            drop(list);
            persist_restore_pids();
        }
    }
}

/// Undo any mute or device override left behind by a previous BoomBox process
/// that did not shut down cleanly.
fn restore_stale_state() {
    // The mute APIs use COM. This runs before either audio thread has
    // initialized it, so do that here or every restore fails with 0x800401F0.
    let com = wasapi::initialize_mta();
    if com.is_err() {
        log::warn!("could not initialize COM for restore: {com:?}");
    }
    let path = restore_path();
    let Ok(text) = std::fs::read_to_string(&path) else {
        return;
    };
    let pids: Vec<u32> = text
        .lines()
        .filter_map(|line| line.trim().parse::<u32>().ok())
        .collect();
    for pid in &pids {
        // Only pids Boom-Box itself muted or moved are recorded here.
        match policy::set_session_mute(*pid, false) {
            Ok(_) => log::info!("restored stale mute for pid {pid}"),
            Err(err) if err.contains("0x80070057") => {}
            Err(err) => log::warn!("could not restore stale mute for pid {pid}: {err}"),
        }
        match policy::set_process_render_device(*pid, None) {
            Ok(()) => log::info!("restored the output of pid {pid}"),
            Err(err) if err.contains("0x80070057") => {}
            Err(err) => log::warn!("could not restore the output of pid {pid}: {err}"),
        }
    }
    let _ = std::fs::remove_file(&path);
    if let Ok(mut list) = RESTORE_PIDS.lock() {
        list.clear();
    }
}

fn clear_restore_state() {
    if let Ok(mut list) = RESTORE_PIDS.lock() {
        list.clear();
    }
    let _ = std::fs::remove_file(restore_path());
}

/// What Windows runs at login: quoted, so a path with spaces works, and
/// `--background`, so the window does not pop up every time you sign in.
fn login_command(exe: &std::path::Path) -> String {
    format!("\"{}\" --background", exe.display())
}

pub fn set_start_on_login(enabled: bool) -> Result<(), String> {
    use winreg::enums::*;
    use winreg::RegKey;
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let (key, _) = hkcu
        .create_subkey("Software\\Microsoft\\Windows\\CurrentVersion\\Run")
        .map_err(|err| err.to_string())?;
    let _ = key.delete_value("Boom-Box");
    if enabled {
        let exe = std::env::current_exe().map_err(|err| err.to_string())?;
        key.set_value("Boom-Box", &login_command(&exe))
            .map_err(|err| err.to_string())?;
    } else {
        let _ = key.delete_value("Boom-Box");
    }
    Ok(())
}

#[derive(Clone, PartialEq)]
struct HostState {
    /// True when we have successfully muted the app's raw Windows session.
    /// Process-loopback capture still sees the audio, so this suppresses the
    /// raw path without moving the app to a silent device.
    muted: bool,
    last_note: String,
    desired_silence: bool,
    next_policy_attempt: Instant,
    /// Where each process of the app was last moved ("" = back to normal).
    /// Telling Windows again, even to the same device, restarts the app's
    /// stream: re-sending it every 0.75 s cut a 20-40 ms hole each time.
    moved_to: HashMap<u32, String>,
}

impl Default for HostState {
    fn default() -> Self {
        Self {
            muted: false,
            last_note: String::new(),
            desired_silence: false,
            next_policy_attempt: Instant::now(),
            moved_to: HashMap::new(),
        }
    }
}

struct Capture {
    pid: u32,
    stop: Arc<AtomicBool>,
    discontinuity: Arc<AtomicBool>,
    last_packet_ms: Arc<AtomicU64>,
    thread: Option<JoinHandle<()>>,
    consumer: ClockBuffer,
    capture_enabled: bool,
    processed_enabled: bool,
    was_processed: bool,
    channel: usize,
    host: HostState,
    capture_peak: f32,
}

struct MicIn {
    stop: Arc<AtomicBool>,
    discontinuity: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    consumer: ClockBuffer,
    device: String,
}

// Small render chunks keep the whole capture -> mix -> render path responsive.
// WASAPI clamps this up to the device period when the hardware needs more.
const RENDER_TARGET_MS: u32 = 8;

fn render_target_frames(buffer_frames: u32, period_frames: u32, target_ms: u32) -> u32 {
    let desired = target_ms.saturating_mul(48); // 48 kHz: 48 frames/ms
    buffer_frames.min(desired.max(period_frames)).max(1)
}

struct RenderOutput {
    client: AudioClient,
    render: AudioRenderClient,
    event: Option<Handle>,
    buffer_frames: u32,
    target_frames: u32,
}

#[derive(Clone)]
struct CaptureSpec {
    pid: u32,
    channel: usize,
    key: String,
    label: String,
    binary: String,
    capture_enabled: bool,
    processed_enabled: bool,
    include_tree: bool,
    host: HostState,
}

struct CaptureScan {
    wanted: Vec<CaptureSpec>,
    live: Vec<LiveApp>,
}

enum Retired {
    Capture(u32, Capture),
    Mic(MicIn),
}

enum CaptureCommand {
    Add(Capture),
    Remove(u32),
    Channel { pid: u32, channel: usize },
    Processed { pid: u32, enabled: bool },
    Host { pid: u32, host: HostState },
}

struct ControlState {
    dsp: DspParams,
    target_profile: Vec<f32>,
    output_device: String,
    mic_cable: String,
    input_device: String,
    channel_outputs: [String; 4],
    playback_id: String,
    sidetone_output: String,
    stream_device: String,
    park_device: String,
    available_outputs: HashSet<String>,
    mic_cable_available: bool,
}

impl ControlState {
    fn read(shared: &Shared) -> Self {
        let outputs = shared
            .outputs
            .lock()
            .map(|devices| devices.clone())
            .unwrap_or_default();
        let mic_cable = lock_string(&shared.mic_cable);
        // With Boom-Box's own devices up, the cleaned microphone goes to
        // Boom-Box Mic only, and not into a VB-CABLE as well.
        let mic_cable_available = boombox_silent_in(shared, &outputs).is_none()
            && outputs
                .iter()
                .any(|device| device.name == mic_cable && looks_like_user_cable(&device.description));
        Self {
            dsp: shared
                .dsp
                .lock()
                .map(|params| *params)
                .unwrap_or_else(|_| DspParams::from_config(&Config::default())),
            target_profile: shared
                .target_profile
                .lock()
                .map(|profile| profile.clone())
                .unwrap_or_default(),
            output_device: lock_string(&shared.output_device),
            mic_cable,
            input_device: lock_string(&shared.input_device),
            channel_outputs: shared
                .channel_outputs
                .lock()
                .map(|outputs| outputs.clone())
                .unwrap_or_else(|_| std::array::from_fn(|_| String::new())),
            playback_id: lock_string(&shared.playback_id),
            sidetone_output: lock_string(&shared.sidetone_output),
            stream_device: lock_string(&shared.stream_device),
            park_device: park_id(shared),
            available_outputs: outputs.into_iter().map(|device| device.name).collect(),
            mic_cable_available,
        }
    }
}

struct AudioBuffers {
    inputs: [Vec<f32>; 4],
    chunk: Vec<f32>,
    mic: Vec<f32>,
    headphones: Vec<f32>,
    stream: Vec<f32>,
    mic_out: Vec<f32>,
    /// Untouched microphone samples, reserved for raw sidetone.
    mic_raw: Vec<f32>,
    /// Headphone output loopback, used as the echo-cancellation reference.
    echo_ref: Vec<f32>,
    /// Mono microphone residual after echo cancellation.
    aec_residual: Vec<f32>,
    sidetone_input: Vec<f32>,
    sidetone: Vec<f32>,
    headphone_bytes: Vec<u8>,
    mic_bytes: Vec<u8>,
    channel_bytes: Vec<u8>,
    channel_buckets: HashMap<String, Vec<f32>>,
}

impl AudioBuffers {
    fn new(block: usize) -> Self {
        Self {
            inputs: std::array::from_fn(|_| vec![0.0; block]),
            chunk: vec![0.0; block],
            mic: vec![0.0; block],
            headphones: vec![0.0; block],
            stream: vec![0.0; block],
            mic_out: vec![0.0; block],
            mic_raw: vec![0.0; block],
            echo_ref: vec![0.0; block],
            aec_residual: vec![0.0; block],
            sidetone_input: vec![0.0; block],
            sidetone: vec![0.0; block],
            headphone_bytes: Vec::with_capacity(block * 4),
            mic_bytes: Vec::with_capacity(block * 4),
            channel_bytes: Vec::with_capacity(block * 4),
            channel_buckets: HashMap::new(),
        }
    }

    fn resize(&mut self, samples: usize) {
        for input in &mut self.inputs {
            input.resize(samples, 0.0);
        }
        self.chunk.resize(samples, 0.0);
        self.mic.resize(samples, 0.0);
        self.headphones.resize(samples, 0.0);
        self.stream.resize(samples, 0.0);
        self.mic_out.resize(samples, 0.0);
        self.mic_raw.resize(samples, 0.0);
        self.echo_ref.resize(samples, 0.0);
        self.aec_residual.resize(samples, 0.0);
        self.sidetone_input.resize(samples, 0.0);
        self.sidetone.resize(samples, 0.0);
    }
}

fn engine(
    shared: Arc<Shared>,
    running: Arc<AtomicBool>,
    commands: Receiver<CaptureCommand>,
    retired_tx: Sender<Retired>,
) {
    let _mmcss = boost_audio_thread();
    #[link(name = "winmm")]
    extern "system" { fn timeBeginPeriod(uPeriod: u32) -> u32; }
    unsafe { let _ = timeBeginPeriod(1); }
    let startup = wasapi::initialize_mta();
    if startup.is_err() {
        let message = format!("Audio startup failed: {startup:?}");
        log::error!("{message}");
        set_status(&shared, &message);
        return;
    }
    log::info!("audio engine started");
    let block = BLOCK_FRAMES * 2;
    let mut buffers = AudioBuffers::new(block);
    let mut render: Option<RenderOutput> = None;
    let mut render_id = String::new();
    let mut render_err = String::new();
    let mut next_render_attempt = Instant::now();
    let mut render_warmup: u8 = 0;
    let mut mic_render: Option<RenderOutput> = None;
    // Cleaned microphone bytes waiting for room in the virtual cable. A cable
    // runs on its own clock, so a block is queued instead of dropped.
    let mut mic_queue: Vec<u8> = Vec::new();
    let mut mic_id = String::new();
    let mut mic_err = String::new();
    let mut next_mic_render_attempt = Instant::now();
    let mut park_keepalive: Option<RenderOutput> = None;
    let mut park_keepalive_id = String::new();
    let mut park_keepalive_err = String::new();
    let mut next_park_attempt = Instant::now();
    let mut park_silence_buf: Vec<u8> = Vec::new();
    let mut captures: HashMap<u32, Capture> = HashMap::new();
    let mut mic_in: Option<MicIn> = None;
    let mut next_mic_attempt = Instant::now();
    let mut echo_ref: Option<MicIn> = None;
    let mut echo_id = String::new();
    let mut next_echo_attempt = Instant::now();
    let mut ambient_aec = AcousticEchoCanceller::new(2048);
    let mut mixer = Mixer::new();
    let mut control_epoch = 0;
    let mut control = ControlState::read(&shared);
    mixer.set_target_profile(&control.target_profile);
    let mut held = [0.0f32; 4];
    let mut held_mic = 0.0f32;
    let mut held_hp = 0.0f32;
    let mut held_in = 0.0f32;
    let mut held_side = 0.0f32;
    let mut held_ref = 0.0f32;
    let mut held_residual = 0.0f32;
    let mut held_channel_in = [0.0f32; 4];
    let mut held_channel_post = [0.0f32; 4];
    let mut sidetone_filter = SidetoneFilter::default();
    let mut ambient_hp = Biquad::design(FilterKind::HighPass, 80.0, 0.0, 0.707, 48_000.0);
    let mut ambient_lp = Biquad::design(FilterKind::LowPass, 9_000.0, 0.0, 0.707, 48_000.0);
    let mut ambient_gate = Gate::new(48_000.0);
    // Keeps room sound and hiss out of your own sidetone without touching the
    // feed that goes to calls.
    let mut cleaned_side_gate = Gate::new(48_000.0);
    let mut mic_spectrum = Spectrum::new(48_000.0);
    let mut side_spectrum = Spectrum::new(48_000.0);
    let mut last_app_update = Instant::now();
    let mut target_status = String::new();
    let mut render_write_err = String::new();
    let mut extras: HashMap<String, Option<RenderOutput>> = HashMap::new();
    let mut stream_out = StreamOutput::default();
    let mut failed_outputs: HashSet<String> = HashSet::new();
    let mut metrics_last = Instant::now();
    let mut m_pad_pre_min = u32::MAX;
    let mut m_pad_pre_max = 0u32;
    let mut m_pad_post_min = u32::MAX;
    let mut m_pad_post_max = 0u32;
    let mut m_write_min = usize::MAX;
    let mut m_write_max = 0usize;
    let mut m_wake_max_us = 0u64;
    let mut m_timeouts = 0u64;
    let mut m_frames_total = 0u64;
    let mut devices: Option<vdev::Devices> = None;
    let mut next_devices_attempt = Instant::now();

    while running.load(Ordering::Relaxed) {
        // Boom-Box's own devices. Starting only binds a port and starts
        // threads; attaching and detaching happen in the background.
        let want_devices = shared.virtual_devices.load(Ordering::Relaxed);
        if want_devices && devices.is_none() && Instant::now() >= next_devices_attempt {
            match vdev::Devices::start(shared.virtual_status.clone(), shared.game_surround.clone()) {
                Ok(started) => devices = Some(started),
                Err(err) => {
                    log::warn!("Boom-Box devices: {err}");
                    if let Ok(mut slot) = shared.virtual_status.lock() {
                        *slot = err;
                    }
                    next_devices_attempt = Instant::now() + Duration::from_secs(10);
                }
            }
        } else if !want_devices {
            if let Some(stopping) = devices.take() {
                stopping.turn_off();
                next_devices_attempt = Instant::now() + Duration::from_secs(5);
            }
        }        while let Ok(command) = commands.try_recv() {
            match command {
                CaptureCommand::Add(capture) => {
                    if let Some(previous) = captures.insert(capture.pid, capture) {
                        let _ = retired_tx.send(Retired::Capture(previous.pid, previous));
                    }
                }
                CaptureCommand::Remove(pid) => {
                    if let Some(capture) = captures.remove(&pid) {
                        let _ = retired_tx.send(Retired::Capture(pid, capture));
                    }
                }
                CaptureCommand::Channel { pid, channel } => {
                    if let Some(capture) = captures.get_mut(&pid) {
                        capture.channel = channel;
                    }
                }
                CaptureCommand::Processed { pid, enabled } => {
                    if let Some(capture) = captures.get_mut(&pid) {
                        capture.processed_enabled = enabled;
                    }
                }
                CaptureCommand::Host { pid, host } => {
                    if let Some(capture) = captures.get_mut(&pid) {
                        capture.host = host;
                    }
                }
            }
        }
        let epoch = shared.control_epoch.load(Ordering::Relaxed);
        if epoch != control_epoch {
            control_epoch = epoch;
            control = ControlState::read(&shared);
            mixer.set_target_profile(&control.target_profile);
            failed_outputs.clear();
        }
        if shared.target_enroll_cancel.swap(false, Ordering::Relaxed) {
            mixer.cancel_target_enrollment();
        }
        if shared.target_enroll.swap(false, Ordering::Relaxed) {
            mixer.start_target_enrollment();
        }

        let wanted = &control.output_device;
        if render.is_none() || wanted != &render_id {
            if Instant::now() >= next_render_attempt {
                // A saved headphone output that no longer exists falls back to
                // the Windows default, which is what the picker shows.
                let opened = if !wanted.is_empty() && !device_exists(wanted, false) {
                    log::warn!("saved output {wanted} is gone; using the Windows default");
                    open_render("")
                } else {
                    open_render(wanted)
                };
                match opened {
                    Ok(client) => {
                        log::info!(
                            "playing the mix to {}",
                            if wanted.is_empty() {
                                "the default output".to_string()
                            } else {
                                wanted.clone()
                            }
                        );
                        render = Some(client);
                        render_err.clear();
                        render_warmup = 0;
                    }
                    Err(err) => {
                        if err != render_err {
                            log::warn!("could not open the headphone output: {err}");
                            render_err = err;
                        }
                        render = None;
                    }
                }
                render_id = wanted.clone();
                next_render_attempt = Instant::now() + Duration::from_millis(500);
            }
        }
        let wanted_mic = if control.mic_cable_available {
            control.mic_cable.as_str()
        } else {
            ""
        };
        if wanted_mic.is_empty() {
            if mic_render.is_some() {
                log::info!("virtual microphone output off");
            }
            mic_render = None;
            mic_queue.clear();
            mic_id.clear();
            mic_err.clear();
        } else if mic_render.is_none() || wanted_mic != mic_id {
            if Instant::now() >= next_mic_render_attempt {
                match open_render_with(wanted_mic, 400_000) {
                    Ok(client) => {
                        mic_queue.clear();
                        log::info!("playing the cleaned microphone to {wanted_mic}");
                        mic_render = Some(client);
                        mic_err.clear();
                    }
                    Err(err) => {
                        if err != mic_err {
                            log::warn!("could not open the virtual microphone output: {err}");
                            mic_err = err;
                        }
                        mic_render = None;
                    }
                }
                mic_id = wanted_mic.to_string();
                next_mic_render_attempt = Instant::now() + Duration::from_millis(500);
            }
        }
        let wanted_park = if shared.silence_apps.load(Ordering::Relaxed) {
            control.park_device.as_str()
        } else {
            ""
        };
        if wanted_park.is_empty() {
            park_keepalive = None;
            park_keepalive_id.clear();
            park_keepalive_err.clear();
        } else if park_keepalive.is_none() || wanted_park != park_keepalive_id {
            if Instant::now() >= next_park_attempt {
                match open_render(wanted_park) {
                    Ok(client) => {
                        log::info!("park sink keepalive open: {wanted_park}");
                        park_keepalive = Some(client);
                        park_keepalive_err.clear();
                    }
                    Err(err) => {
                        if err != park_keepalive_err {
                            log::warn!("could not open park sink keepalive {wanted_park}: {err}");
                            park_keepalive_err = err;
                        }
                        park_keepalive = None;
                    }
                }
                park_keepalive_id = wanted_park.to_string();
                next_park_attempt = Instant::now() + Duration::from_millis(500);
            }
        }
        if let Some(output) = park_keepalive.as_mut() {
            let space = output.client.get_available_space_in_frames().unwrap_or(0);
            if space > 0 {
                let bytes_needed = space as usize * 8;
                if park_silence_buf.len() < bytes_needed {
                    park_silence_buf.resize(bytes_needed, 0);
                }
                let flags = wasapi::BufferFlags { data_discontinuity: false, silent: true, timestamp_error: false };
                if output.render.write_to_device(&park_silence_buf[..bytes_needed], Some(flags)).is_err() {
                    park_keepalive = None;
                    next_park_attempt = Instant::now() + Duration::from_millis(500);
                }
            }
        }
        let wanted_in = &control.input_device;
        let mic_stale = match &mic_in {
            None => true,
            Some(open) => {
                open.device != *wanted_in
                    || open
                        .thread
                        .as_ref()
                        .is_none_or(|thread| thread.is_finished())
            }
        };
        if mic_stale && Instant::now() >= next_mic_attempt {
            if let Some(old) = mic_in.take() {
                let _ = retired_tx.send(Retired::Mic(old));
            }
            mic_in = Some(start_mic(wanted_in));
            next_mic_attempt = Instant::now() + Duration::from_millis(500);
        }

        // Ambient sidetone needs a reference of what is playing in the
        // headset. Capture the render endpoint in loopback mode so the
        // canceller can subtract headset bleed from the microphone.
        let wanted_echo = if shared.sidetone_ambient.load(Ordering::Relaxed) {
            control.output_device.as_str()
        } else {
            ""
        };
        if wanted_echo.is_empty() {
            if let Some(old) = echo_ref.take() {
                let _ = retired_tx.send(Retired::Mic(old));
            }
            echo_id.clear();
        } else if echo_ref.is_none() || echo_id != wanted_echo {
            if let Some(old) = echo_ref.take() {
                let _ = retired_tx.send(Retired::Mic(old));
            }
            echo_ref = Some(start_echo_ref(wanted_echo));
            echo_id = wanted_echo.to_string();
            ambient_aec.reset();
            next_echo_attempt = Instant::now() + Duration::from_millis(500);
        }
        let _ = &mut next_echo_attempt;

        let Some(render_output) = render.as_ref() else {
            thread::sleep(Duration::from_millis(10));
            continue;
        };
        let wake_start = Instant::now();
        if let Some(event) = render_output.event.as_ref() {
            if event.wait_for_event(200).is_err() {
                m_timeouts += 1;
                continue;
            }
        }
        let wake_us = wake_start.elapsed().as_micros() as u64;
        if wake_us > m_wake_max_us {
            m_wake_max_us = wake_us;
        }
        let buf_frames = render_output.buffer_frames;
        let tgt_frames = render_output.target_frames;
        let space = match render_output.client.get_available_space_in_frames() {
            Ok(space) => space,
            Err(_) => {
                render = None;
                next_render_attempt = Instant::now() + Duration::from_millis(500);
                continue;
            }
        };
        let padding = buf_frames.saturating_sub(space);
        let frames = (space as usize).min(tgt_frames.saturating_sub(padding) as usize);
        if frames == 0 {
            continue;
        }
        let pad_post = padding.saturating_add(frames as u32);
        m_pad_pre_min = m_pad_pre_min.min(padding);
        m_pad_pre_max = m_pad_pre_max.max(padding);
        m_pad_post_min = m_pad_post_min.min(pad_post);
        m_pad_post_max = m_pad_post_max.max(pad_post);
        m_write_min = m_write_min.min(frames);
        m_write_max = m_write_max.max(frames);
        m_frames_total += frames as u64;
        let samples = frames * 2;
        let block = samples;
        buffers.resize(samples);
        for input in &mut buffers.inputs {
            input.fill(0.0);
        }
        let mut dead_captures = Vec::new();
        for (pid, capture) in captures.iter_mut() {
            if let Some(thread) = capture.thread.as_ref() {
                if thread.is_finished() {
                    log::warn!("capture thread for pid {} died; retiring for control-thread restart", pid);
                    dead_captures.push(*pid);
                    continue;
                }
            }
            if !capture.capture_enabled {
                continue;
            }
            if capture.processed_enabled != capture.was_processed {
                capture.consumer.reset();
                capture.capture_peak = 0.0;
                capture.was_processed = capture.processed_enabled;
            }
            if !capture.processed_enabled {
                // Drain to prevent producer backlog while capture is disabled.
                let _ = capture.consumer.read(&mut buffers.chunk);
                capture.capture_peak = 0.0;
                static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs();
                let prev = LAST.load(Ordering::Relaxed);
                if now.saturating_sub(prev) >= 5 && LAST.compare_exchange(prev, now, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
                    log::warn!("capture not processed_enabled pid={} ch={} muted={}", pid, capture.channel, capture.host.muted);
                }
                continue;
            }
            if capture.discontinuity.swap(false, Ordering::Relaxed) {
                capture.consumer.reset();
                capture.capture_peak = 0.0;
            }
            let idle_ms = now_ms().saturating_sub(capture.last_packet_ms.load(Ordering::Relaxed));
            let queued = capture.consumer.queued_frames();
            let mut got = if idle_ms > 200 && queued == 0 {
                buffers.chunk.fill(0.0);
                0
            } else {
                capture.consumer.read(&mut buffers.chunk)
            };
            if capture.discontinuity.swap(false, Ordering::Relaxed) {
                capture.consumer.reset();
                buffers.chunk.fill(0.0);
                capture.capture_peak = 0.0;
                got = 0;
            }
            for sample in &mut buffers.chunk {
                if !sample.is_finite() {
                    *sample = 0.0;
                }
            }
            let mut peak = 0.0f32;
            for &sample in &buffers.chunk {
                let a = sample.abs();
                if a > peak {
                    peak = a;
                }
            }
            let mut constant_dropped = false;
            if got > 0 && peak > 0.6 {
                let first = buffers.chunk[0];
                constant_dropped = buffers
                    .chunk
                    .iter()
                    .all(|sample| (*sample - first).abs() < 0.00001);
                if constant_dropped {
                    static LAST: std::sync::atomic::AtomicU64 =
                        std::sync::atomic::AtomicU64::new(0);
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs();
                    let prev = LAST.load(Ordering::Relaxed);
                    if now.saturating_sub(prev) >= 5
                        && LAST
                            .compare_exchange(prev, now, Ordering::Relaxed, Ordering::Relaxed)
                            .is_ok()
                    {
                        log::warn!(
                            "dropping constant capture for pid {} (val {:.5} peak {:.2})",
                            pid,
                            first,
                            peak
                        );
                    }
                    capture.consumer.reset();
                }
            }
            if constant_dropped {
                buffers.chunk.fill(0.0);
                capture.capture_peak = 0.0;
                got = 0;
                peak = 0.0;
            }
            capture.capture_peak = if got == 0 {
                capture.capture_peak * 0.85
            } else {
                peak.max(capture.capture_peak * 0.85)
            };
            for (dst, sample) in buffers.inputs[capture.channel]
                .iter_mut()
                .zip(&buffers.chunk)
            {
                *dst += *sample;
            }
        }
        if let Some(open) = devices.as_mut() {
            open.add_channels(&mut buffers.inputs, &mut buffers.chunk);
        }
        for pid in dead_captures {
            if let Some(capture) = captures.remove(&pid) {
                let _ = retired_tx.send(Retired::Capture(pid, capture));
            }
        }
        buffers.mic.fill(0.0);
        if let Some(open) = mic_in.as_mut() {
            if open.discontinuity.swap(false, Ordering::Relaxed) {
                open.consumer.reset();
            }
            open.consumer.read(&mut buffers.mic);
            if open.discontinuity.swap(false, Ordering::Relaxed) {
                open.consumer.reset();
                buffers.mic.fill(0.0);
            }
        }
        buffers.echo_ref.fill(0.0);
        if let Some(open) = echo_ref.as_mut() {
            if open.discontinuity.swap(false, Ordering::Relaxed) {
                open.consumer.reset();
            }
            open.consumer.read(&mut buffers.echo_ref);
            if open.discontinuity.swap(false, Ordering::Relaxed) {
                open.consumer.reset();
                buffers.echo_ref.fill(0.0);
            }
        }
        // Keep an untouched copy before the mixer runs. Raw sidetone must not
        // inherit the gate, model, compressor, EQ, or target-speaker delay.
        buffers.mic_raw.copy_from_slice(&buffers.mic);
        let params = &control.dsp;
        let channel_outputs = &control.channel_outputs;
        let playback = &control.playback_id;
        let park_device = &control.park_device;
        let available_outputs = &control.available_outputs;
        for index in 0..4 {
            let dest = &channel_outputs[index];
            let usable = !dest.is_empty()
                && dest != playback
                && dest != park_device
                && available_outputs.contains(dest)
                && !failed_outputs.contains(dest);
            mixer.route_main[index] = !usable;
            if !dest.is_empty()
                && dest != playback
                && dest != park_device
                && available_outputs.contains(dest)
                && !usable
            {
                if failed_outputs.insert(dest.clone()) {
                    log::warn!("channel output {dest} is unavailable; using the headphone mix");
                }
            }
        }
        let mut peaks: BlockPeaks = mixer.process(
            params,
            [
                &buffers.inputs[0],
                &buffers.inputs[1],
                &buffers.inputs[2],
                &buffers.inputs[3],
            ],
            &buffers.mic,
            &mut buffers.headphones,
            &mut buffers.stream,
            &mut buffers.mic_out,
        );
        if let Some(result) = mixer.take_target_enrollment() {
            if let Ok(mut slot) = shared.target_enrollment.lock() {
                *slot = Some(result);
            }
        }
        let status = mixer.target_status();
        if status != target_status {
            target_status = status.to_string();
            if let Ok(mut slot) = shared.target_status.lock() {
                *slot = target_status.clone();
            }
        }
        let info = mixer.target_enrollment_info();
        shared.enroll_active.store(info.active, Ordering::Relaxed);
        shared.enroll_good.store(info.good, Ordering::Relaxed);
        shared.enroll_rejected.store(info.rejected, Ordering::Relaxed);
        shared.enroll_elapsed.store(info.elapsed_ms, Ordering::Relaxed);
        shared.enroll_peak.store(store_f32(info.peak), Ordering::Relaxed);
        let mut capture_sum = 0.0f32;
        for b in &buffers.inputs {
            for s in b {
                capture_sum += s.abs();
            }
        }
        let mut post_sum = 0.0f32;
        for c in 0..4 {
            for s in mixer.channel_out[c].iter().take(block) {
                post_sum += s.abs();
            }
        }
        if capture_sum < 0.0001 && post_sum > 0.01 {
            static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let prev = LAST.load(Ordering::Relaxed);
            if now.saturating_sub(prev) >= 2
                && LAST
                    .compare_exchange(prev, now, Ordering::Relaxed, Ordering::Relaxed)
                    .is_ok()
            {
                log::warn!("anomaly: capture input near-silent but post-fader output nonzero (cap={capture_sum:.6} post={post_sum:.6})");
            }
        }
        let force_ignore_echo = shared.force_ignore_echo.load(Ordering::Relaxed);
        let monitoring = shared.monitor_mic.load(Ordering::Relaxed);
        // Raw is a separate, always-on signal. It deliberately ignores the
        // voice model, gate, compressor, mic mute, and force_ignore_echo.
        let raw_sidetone = monitoring && shared.sidetone_raw.load(Ordering::Relaxed);
        let ambient_sidetone = monitoring && shared.sidetone_ambient.load(Ordering::Relaxed);
        let cleaned_sidetone = monitoring && !raw_sidetone && !ambient_sidetone && !force_ignore_echo;
        let own_sidetone = monitoring
            && !control.sidetone_output.is_empty()
            && control.sidetone_output != *playback;
        let sidetone_id: &str = if own_sidetone { control.sidetone_output.as_str() } else { "" };
        let gain = load_f32(shared.sidetone_volume.load(Ordering::Relaxed));
        buffers.sidetone.fill(0.0);
        buffers.aec_residual.fill(0.0);
        if raw_sidetone {
            // Optional DC blocker, microphone trim, sidetone gain, and a soft
            // ceiling. No lookahead, gate, model, or target-speaker delay.
            sidetone_filter.render(
                &mut buffers.sidetone,
                &buffers.mic_raw,
                gain,
                control.dsp.mic.input_gain,
                control.dsp.mic.highpass,
            );
        } else if ambient_sidetone {
            // Remove headset bleed first, then keep only the near-field bubble.
            // The expander is gentle: distant room noise falls away, close voice
            // and keyboard sounds still pass.
            let gate_params = GateParams {
                enabled: true,
                threshold_db: load_f32(shared.ambient_threshold.load(Ordering::Relaxed)),
                range_db: load_f32(shared.ambient_range.load(Ordering::Relaxed)),
                attack_ms: 2.0,
                hold_ms: 160.0,
                release_ms: 250.0,
                hysteresis_db: 6.0,
            };
            ambient_gate.set(&gate_params, 48_000.0);
            for frame in 0..(buffers.sidetone_input.len() / 2) {
                let i = frame * 2;
                let mic = 0.5 * (buffers.mic_raw[i] + buffers.mic_raw[i + 1]);
                let reference = 0.5 * (buffers.echo_ref[i] + buffers.echo_ref[i + 1]);
                let residual = ambient_aec.process(mic, reference);
                buffers.aec_residual[i] = residual;
                buffers.aec_residual[i + 1] = residual;
                let filtered = ambient_lp.process(ambient_hp.process(residual));
                let gated = filtered * ambient_gate.gain_for(filtered.abs());
                buffers.sidetone_input[i] = gated;
                buffers.sidetone_input[i + 1] = gated;
            }
            sidetone_filter.render(
                &mut buffers.sidetone,
                &buffers.sidetone_input,
                gain,
                1.0,
                false,
            );
        } else if cleaned_sidetone {
            let side_gate = GateParams {
                enabled: true,
                threshold_db: -46.0,
                range_db: 30.0,
                attack_ms: 2.0,
                hold_ms: 200.0,
                release_ms: 200.0,
                hysteresis_db: 6.0,
            };
            cleaned_side_gate.set(&side_gate, 48_000.0);
            for (dst, src) in buffers
                .sidetone
                .chunks_exact_mut(2)
                .zip(buffers.mic_out.chunks_exact(2))
            {
                let level = 0.5 * (src[0].abs() + src[1].abs());
                let open = cleaned_side_gate.gain_for(level) * gain;
                dst[0] = src[0] * open;
                dst[1] = src[1] * open;
            }
            limit_samples(&mut buffers.sidetone);
        }
        if monitoring {
            if own_sidetone {
                write_extra(&mut extras, sidetone_id, &buffers.sidetone, &mut buffers.channel_bytes);
            } else {
                // Gain is already applied above.
                mix_sidetone(&mut buffers.headphones, &buffers.sidetone, 1.0);
            }
        }
        let side_peak = if monitoring {
            buffers
                .sidetone
                .iter()
                .copied()
                .map(f32::abs)
                .fold(0.0, f32::max)
        } else {
            0.0
        };
        held_side = side_peak.max(held_side * 0.97);
        shared
            .sidetone_peak
            .store(store_f32(held_side), Ordering::Relaxed);
        shared
            .sidetone_rms
            .store(store_f32(rms_of(&buffers.sidetone)), Ordering::Relaxed);
        shared
            .mic_rms
            .store(store_f32(rms_of(&buffers.mic_out)), Ordering::Relaxed);
        held_in = peak_of(&buffers.mic_raw).max(held_in * 0.97);
        shared
            .mic_in_peak
            .store(store_f32(held_in), Ordering::Relaxed);
        shared
            .mic_in_rms
            .store(store_f32(rms_of(&buffers.mic_raw)), Ordering::Relaxed);
        held_ref = peak_of(&buffers.echo_ref).max(held_ref * 0.97);
        shared
            .aec_ref_peak
            .store(store_f32(held_ref), Ordering::Relaxed);
        shared
            .aec_ref_rms
            .store(store_f32(rms_of(&buffers.echo_ref)), Ordering::Relaxed);
        held_residual = peak_of(&buffers.aec_residual).max(held_residual * 0.97);
        shared
            .aec_residual_peak
            .store(store_f32(held_residual), Ordering::Relaxed);
        shared
            .aec_residual_rms
            .store(store_f32(rms_of(&buffers.aec_residual)), Ordering::Relaxed);
        shared
            .aec_lag
            .store(ambient_aec.lag() as u32, Ordering::Relaxed);
        shared
            .aec_frozen
            .store(ambient_aec.is_frozen(), Ordering::Relaxed);
        for sample in &buffers.mic_raw {
            mic_spectrum.process(*sample);
        }
        for sample in &buffers.sidetone {
            side_spectrum.process(*sample);
        }
        for (index, level) in mic_spectrum.levels().iter().enumerate() {
            shared.mic_spectrum[index].store(store_f32(*level), Ordering::Relaxed);
        }
        for (index, level) in side_spectrum.levels().iter().enumerate() {
            shared.sidetone_spectrum[index].store(store_f32(*level), Ordering::Relaxed);
        }
        // The stream mix goes only to a device picked for it, never to the
        // headphones, the microphone cable or the silent "Move apps to" device.
        let stream_id = control.stream_device.as_str();
        let stream_ok = control.dsp.stream_mix
            && !stream_id.is_empty()
            && stream_id != playback.as_str()
            && stream_id != control.mic_cable
            && stream_id != control.park_device
            && control.available_outputs.contains(stream_id);
        stream_out.write(
            if stream_ok { stream_id } else { "" },
            &buffers.stream,
            &mut buffers.channel_bytes,
        );
        if let Some(open) = devices.as_mut() {
            let mic = if force_ignore_echo { None } else { Some(buffers.mic_out.as_slice()) };
            let stream = if control.dsp.stream_mix { Some(buffers.stream.as_slice()) } else { None };
            open.write_lines(mic, stream, block);
        }        write_channel_outputs(
            &mut extras,
            channel_outputs,
            playback,
            sidetone_id,
            &mixer,
            block,
            &mut buffers.headphones,
            &mut failed_outputs,
            &mut buffers.channel_buckets,
            &mut buffers.channel_bytes,
        );
        limit_samples(&mut buffers.headphones);
        peaks.headphones = buffers
            .headphones
            .iter()
            .copied()
            .map(f32::abs)
            .fold(0.0, f32::max);
        for index in 0..4 {
            held[index] = peaks.channels[index].max(held[index] * 0.97);
            shared.channel_peak[index].store(store_f32(held[index]), Ordering::Relaxed);
            held_channel_in[index] =
                peak_of(&buffers.inputs[index]).max(held_channel_in[index] * 0.97);
            held_channel_post[index] = mixer.channel_out[index]
                .iter()
                .take(block)
                .copied()
                .map(f32::abs)
                .fold(0.0f32, f32::max)
                .max(held_channel_post[index] * 0.97);
            shared.channel_in_peak[index].store(store_f32(held_channel_in[index]), Ordering::Relaxed);
            shared.channel_post_peak[index].store(store_f32(held_channel_post[index]), Ordering::Relaxed);
        }
        held_mic = peaks.mic.max(held_mic * 0.97);
        held_hp = peaks.headphones.max(held_hp * 0.97);
        shared
            .mic_peak
            .store(store_f32(held_mic), Ordering::Relaxed);
        shared
            .headphone_peak
            .store(store_f32(held_hp), Ordering::Relaxed);
        if last_app_update.elapsed() >= Duration::from_millis(100) {
            if let Ok(mut apps) = shared.apps.lock() {
                for app in apps.iter_mut() {
                    if let Some(pid) = app.pid {
                        if let Some(capture) = captures.get(&pid) {
                            app.capture_peak = capture.capture_peak;
                        }
                    }
                }
            }
            last_app_update = Instant::now();
        }
        if render_warmup > 0 {
            render_warmup -= 1;
            buffers.headphones.fill(0.0);
        }
        for s in &mut buffers.headphones {
            if !s.is_finite() {
                *s = 0.0;
            }
            *s = soft_limit(*s);
        }
        f32_bytes_into(&buffers.headphones, &mut buffers.headphone_bytes);
        let write_result = render
            .as_ref()
            .expect("render output checked above")
            .render
            .write_to_device(&buffers.headphone_bytes, None);
        if let Err(err) = write_result {
            let message = err.to_string();
            if message != render_write_err {
                log::warn!("could not write the mix to the headphones: {message}");
                render_write_err = message;
            }
            render = None;
            next_render_attempt = Instant::now() + Duration::from_millis(500);
            continue;
        }
        if !force_ignore_echo {
            if let Some(output) = mic_render.as_ref() {
                f32_bytes_into(&buffers.mic_out, &mut buffers.mic_bytes);
                mic_queue.extend_from_slice(&buffers.mic_bytes);
                // Keep at most 60 ms queued (8 bytes per stereo frame). If the
                // cable stalls longer than that, the oldest audio goes first.
                let cap = 2_880 * 8;
                if mic_queue.len() > cap {
                    let extra = mic_queue.len() - cap;
                    mic_queue.drain(..extra);
                }
                let space = output.client.get_available_space_in_frames().unwrap_or(0) as usize;
                let writable = (mic_queue.len() / 8).min(space);
                if writable > 0 {
                    if output
                        .render
                        .write_to_device(&mic_queue[..writable * 8], None)
                        .is_err()
                    {
                        mic_render = None;
                        mic_queue.clear();
                        next_mic_render_attempt = Instant::now() + Duration::from_millis(500);
                    } else {
                        mic_queue.drain(..writable * 8);
                    }
                }
            }
        }
        if metrics_last.elapsed() >= Duration::from_secs(1) {
            let write_min = if m_write_min == usize::MAX { 0 } else { m_write_min };
            let pad_pre_min = if m_pad_pre_min == u32::MAX { 0 } else { m_pad_pre_min };
            let pad_post_min = if m_pad_post_min == u32::MAX { 0 } else { m_pad_post_min };
            let mut cap_q_min = usize::MAX;
            let mut cap_q_max = 0usize;
            let mut cap_underruns = 0u64;
            let mut cap_drops = 0u64;
            let mut cap_detail = String::new();
            for (pid, capture) in captures.iter_mut() {
                let q = capture.consumer.queued_frames();
                cap_q_min = cap_q_min.min(q);
                cap_q_max = cap_q_max.max(q);
                let u = capture.consumer.take_underruns();
                let d = capture.consumer.take_drops();
                cap_underruns += u;
                cap_drops += d;
                use std::fmt::Write as _;
                let _ = write!(
                    cap_detail,
                    " p{}:q{}u{}d{}s{:+.2}t{}",
                    pid,
                    q,
                    u,
                    d,
                    capture.consumer.speed_offset_percent(),
                    capture.consumer.target_frames()
                );
            }
            if cap_q_min == usize::MAX {
                cap_q_min = 0;
            }
            let (mic_q, mic_underruns, mic_drops) = if let Some(open) = mic_in.as_mut() {
                let q = open.consumer.queued_frames();
                let u = open.consumer.take_underruns();
                let d = open.consumer.take_drops();
                (q, u, d)
            } else {
                (0, 0, 0)
            };
            let (game_gain, chat_gain) = boombox_engine::balance_gains(control.dsp.balance);
            let mut active_ch = None;
            for ch in 0..4usize {
                let mut p = 0.0f32;
                for &s in &buffers.inputs[ch] { let a = s.abs(); if a > p { p = a; } }
                if p > 0.0001 { active_ch = Some((ch, p)); break; }
            }
            let mut out_peak = 0.0f32;
            for &s in &buffers.headphones { let a = s.abs(); if a > out_peak { out_peak = a; } }
            if let Some((ch, in_peak)) = active_ch {
                let ch_vol = control.dsp.channels[ch].volume;
                let factor = match ch { 0 => game_gain, 1 => chat_gain, _ => 1.0 };
                let master = control.dsp.master;
                log::info!("gain-audit ch={} in_peak={:.4} ch_fader={:.3} chatmix={:.3} master={:.3} final_out_peak={:.4}", ch, in_peak, ch_vol, factor, master, out_peak);
            } else {
                log::info!("gain-audit no_active_input master={:.3} final_out_peak={:.4}", control.dsp.master, out_peak);
            }
            log::info!(
                "render-metrics buf={buf_frames} target={tgt_frames} pad_pre={pad_pre_min}..{m_pad_pre_max} pad_post={pad_post_min}..{m_pad_post_max} write={write_min}..{m_write_max} wake_max_ms={:.2} timeouts={m_timeouts} frames={m_frames_total} cap_q={cap_q_min}..{cap_q_max} cap_u={cap_underruns} cap_d={cap_drops} mic_q={mic_q} mic_u={mic_underruns} mic_d={mic_drops} mic_in={held_in:.4} mic_out={held_mic:.4} side={held_side:.4} aec_lag={} aec_frozen={}{cap_detail}",
                m_wake_max_us as f64 / 1000.0,
                ambient_aec.lag(),
                ambient_aec.is_frozen(),
            );
            metrics_last = Instant::now();
            m_pad_pre_min = u32::MAX;
            m_pad_pre_max = 0;
            m_pad_post_min = u32::MAX;
            m_pad_post_max = 0;
            m_write_min = usize::MAX;
            m_write_max = 0;
            m_wake_max_us = 0;
            m_timeouts = 0;
            m_frames_total = 0;
        }
    }

    // Restore directly here. Handing these to the control thread at shutdown
    // races with that thread exiting, which left apps muted/parked.
    for (pid, capture) in captures.drain() {
        stop_capture(pid, capture);
    }
    if let Some(open) = mic_in.take() {
        let _ = retired_tx.send(Retired::Mic(open));
    }
}

fn stop_capture(pid: u32, mut capture: Capture) {
    capture.stop.store(false, Ordering::Relaxed);
    if let Some(thread) = capture.thread.take() {
        let _ = thread.join();
    }
    // Always restore the app, even if we never finished muting it. Session
    // mute survives a restart on Windows, so leaving it set is how an app
    // ends up with no sound after BoomBox closes.
    match policy::set_session_mute(pid, false) {
        Ok(_) => log::info!("unmuted restored app pid {pid}"),
        Err(err) if err.contains("0x80070057") => {}
        Err(err) => log::warn!("could not unmute pid {pid}: {err}"),
    }
    // Also clear any old-style silent-sink override from earlier versions.
    match policy::set_process_render_device(pid, None) {
        Ok(()) => log::info!("cleared the output override for pid {pid}"),
        Err(err) if err.contains("0x80070057") => {}
        Err(err) => log::warn!("could not clear the output override for pid {pid}: {err}"),
    }
    forget_restore_pid(pid);
}

fn stop_mic(mut open: MicIn) {
    open.stop.store(false, Ordering::Relaxed);
    if let Some(thread) = open.thread.take() {
        let _ = thread.join();
    }
}

fn start_mic(device: &str) -> MicIn {
    let (producer, consumer) = RingBuffer::<f32>::new(16_384);
    let stop = Arc::new(AtomicBool::new(true));
    let stop_thread = Arc::clone(&stop);
    let discontinuity = Arc::new(AtomicBool::new(false));
    let discontinuity_thread = Arc::clone(&discontinuity);
    let last_packet_ms = Arc::new(AtomicU64::new(now_ms()));
    let packet_ms = Arc::clone(&last_packet_ms);
    let device_thread = device.to_string();
    let thread = thread::Builder::new()
        .name("boombox-mic".into())
        .spawn(move || capture_mic(&device_thread, producer, stop_thread, discontinuity_thread, packet_ms))
        .ok();
    MicIn {
        stop,
        discontinuity,
        thread,
        consumer: ClockBuffer::new(consumer, true).with_target(720),
        device: device.to_string(),
    }
}

fn start_echo_ref(device: &str) -> MicIn {
    let (producer, consumer) = RingBuffer::<f32>::new(16_384);
    let stop = Arc::new(AtomicBool::new(true));
    let stop_thread = Arc::clone(&stop);
    let discontinuity = Arc::new(AtomicBool::new(false));
    let discontinuity_thread = Arc::clone(&discontinuity);
    let last_packet_ms = Arc::new(AtomicU64::new(now_ms()));
    let packet_ms = Arc::clone(&last_packet_ms);
    let device_thread = device.to_string();
    let thread = thread::Builder::new()
        .name("boombox-echo-ref".into())
        .spawn(move || {
            capture_echo_ref(&device_thread, producer, stop_thread, discontinuity_thread, packet_ms)
        })
        .ok();
    MicIn {
        stop,
        discontinuity,
        thread,
        consumer: ClockBuffer::new(consumer, false),
        device: device.to_string(),
    }
}

fn note_once(host: &mut HostState, message: String) {
    if host.last_note != message {
        log::warn!("{message}");
        host.last_note = message;
    }
}

/// Suppress an app's raw playback so only Boom-Box's mix is heard.
///
/// With a "Move apps to" device (`park`), the app is pointed at that silent
/// device. Process loopback still records it there. Without one, its Windows
/// audio session is muted instead; on some Windows builds that also silences
/// the loopback, so the app goes quiet in Boom-Box too (seen on 26300, where
/// every capture read 0% while muted). Both are undone on exit and, after a
/// crash, on the next start.
///
/// Returns true when the raw path is reliably suppressed.
fn apply_host(pid: u32, members: &[u32], host: &mut HostState, silence: bool, park: &str) -> bool {
    let now = Instant::now();
    if host.desired_silence != silence {
        host.desired_silence = silence;
        host.next_policy_attempt = now;
    }
    if now < host.next_policy_attempt {
        return host.muted;
    }
    let targets: &[u32] = if members.is_empty() { std::slice::from_ref(&pid) } else { members };
    let mut changed_any = false;
    let mut failed = false;
    for &member in targets {
        let want = if silence { park } else { "" };
        let result = if park.is_empty() && !host.moved_to.values().any(|to| !to.is_empty()) {
            policy::set_session_mute(member, silence).map(|_| ())
        } else if host.moved_to.get(&member).map(String::as_str) == Some(want) {
            // Already there. Telling Windows again would restart the stream.
            Ok(())
        } else {
            // Never leave a mute from an earlier run on a moved app.
            let _ = policy::set_session_mute(member, false);
            let moved = policy::set_process_render_device(member, (!want.is_empty()).then_some(want));
            if moved.is_ok() {
                log::info!("moved pid {member} to {}", if want.is_empty() { "its default output" } else { want });
            }
            if moved.is_ok() {
                host.moved_to.insert(member, want.to_string());
            }
            moved
        };
        match result {
            Ok(_) => {
                changed_any = true;
                if silence {
                    remember_restore_pid(member);
                }
            }
            // Process already exited. Nothing left to restore.
            Err(err) if err.contains("0x80070057") => {}
            Err(err) => {
                failed = true;
                note_once(host, format!("could not set mute for pid {member}: {err}"));
            }
        }
    }
    if changed_any || !failed {
        host.muted = silence;
        host.last_note.clear();
    }
    host.next_policy_attempt = if failed {
        now + Duration::from_secs(1)
    } else {
        now + Duration::from_millis(750)
    };
    host.muted
}

fn control_thread(
    shared: Arc<Shared>,
    running: Arc<AtomicBool>,
    commands: Sender<CaptureCommand>,
    retired_rx: Receiver<Retired>,
) {
    let _ = wasapi::initialize_mta();
    let mut known: HashMap<u32, CaptureSpec> = HashMap::new();
    let mut seen_sessions = HashSet::new();
    // Processed-mix flapping stabilization: require the verdict to persist
    // across a couple of scans before switching the capture path.
    const PROCESSED_STABLE_SCANS: u8 = 2;
    let mut processed_applied: HashMap<u32, bool> = HashMap::new();
    let mut processed_pending: HashMap<u32, u8> = HashMap::new();
    let mut device_sig = String::new();
    let mut apps_sig = String::new();
    let mut defaults_on = false;
    let mut output_epoch = 0;
    let mut last_scan = Instant::now() - Duration::from_millis(500);
    let mut last_devices = Instant::now() - Duration::from_secs(1);
    let mut last_diag = Instant::now() - Duration::from_secs(1);

    // Windows keeps a per-app default device. If Boom-Box itself was ever
    // moved, it would read that device as "the default" and never see its
    // own default changes land.
    let _ = policy::set_process_render_device(std::process::id(), None);
    let mut last_defaults = Instant::now() - Duration::from_secs(5);
    while running.load(Ordering::Relaxed) {
        let epoch = shared.output_epoch.load(Ordering::Relaxed);
        if epoch != output_epoch || last_devices.elapsed() >= Duration::from_secs(1) {
            output_epoch = epoch;
            refresh_devices(&shared, &mut device_sig);
            last_devices = Instant::now();
        }
        if last_scan.elapsed() >= Duration::from_millis(500) {
            let scan = scan_captures(&shared, &mut seen_sessions, &mut known);
            let wanted: HashSet<u32> = scan.wanted.iter().map(|spec| spec.pid).collect();
            for pid in known.keys().copied().collect::<Vec<_>>() {
                if !wanted.contains(&pid) {
                    known.remove(&pid);
                    let _ = commands.send(CaptureCommand::Remove(pid));
                }
            }
            for spec in scan.wanted {
                if let Some(previous) = known.get(&spec.pid) {
                    if previous.channel != spec.channel {
                        let _ = commands.send(CaptureCommand::Channel {
                            pid: spec.pid,
                            channel: spec.channel,
                        });
                    }
                    // Require the processed-mix verdict to persist across a
                    // couple of scans before switching, so transient routing
                    // or session flaps can't repeatedly reset the capture path.
                    let desired = spec.processed_enabled;
                    let applied = processed_applied
                        .get(&spec.pid)
                        .copied()
                        .unwrap_or(previous.processed_enabled);
                    if applied == desired {
                        processed_pending.insert(spec.pid, 0);
                    } else {
                        let streak = processed_pending
                            .get(&spec.pid)
                            .copied()
                            .unwrap_or(0)
                            .saturating_add(1);
                        if streak >= PROCESSED_STABLE_SCANS {
                            let _ = commands.send(CaptureCommand::Processed {
                                pid: spec.pid,
                                enabled: desired,
                            });
                            log::info!(
                                "{} processed mix for {} (pid {})",
                                if desired { "enabled" } else { "disabled" },
                                spec.label,
                                spec.pid
                            );
                            processed_applied.insert(spec.pid, desired);
                            processed_pending.insert(spec.pid, 0);
                        } else {
                            processed_pending.insert(spec.pid, streak);
                        }
                    }
                    if previous.host != spec.host {
                        let _ = commands.send(CaptureCommand::Host {
                            pid: spec.pid,
                            host: spec.host.clone(),
                        });
                    }
                    known.insert(spec.pid, spec);
                } else {
                    let capture = start_capture(spec.clone());
                    let _ = commands.send(CaptureCommand::Add(capture));
                    processed_applied.insert(spec.pid, spec.processed_enabled);
                    known.insert(spec.pid, spec);
                }
            }
            if let Ok(mut slot) = shared.apps.lock() {
                *slot = scan.live;
            }
            let summary = shared
                .apps
                .lock()
                .map(|apps| {
                    apps.iter()
                        .map(|app| format!("{} ({})", app.label, app.pid.unwrap_or(0)))
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            if summary != apps_sig {
                if summary.is_empty() {
                    log::info!("no programs are playing audio");
                } else {
                    log::info!("programs playing: {summary}");
                }
                apps_sig = summary;
            }
            last_scan = Instant::now();
        }
        if last_defaults.elapsed() >= Duration::from_secs(1) {
            sync_windows_default(&shared, &mut defaults_on);
            last_defaults = Instant::now();
        }
        while let Ok(retired) = retired_rx.try_recv() {
            retire(retired, &mut known);
        }
        // Drop side-map entries for captures that no longer exist.
        processed_applied.retain(|pid, _| known.contains_key(pid));
        processed_pending.retain(|pid, _| known.contains_key(pid));
        if last_diag.elapsed() >= Duration::from_secs(1) {
            let note = diagnostic(&shared);
            log::info!("{note}");
            set_status(&shared, &note);
            last_diag = Instant::now();
        }
        thread::sleep(Duration::from_millis(5));
    }

    if defaults_on {
        restore_windows_defaults(&shared);
    }
    while let Ok(retired) = retired_rx.recv() {
        retire(retired, &mut known);
    }
}

fn retire(retired: Retired, known: &mut HashMap<u32, CaptureSpec>) {
    match retired {
        Retired::Capture(pid, capture) => {
            known.remove(&pid);
            stop_capture(pid, capture);
        }
        Retired::Mic(open) => stop_mic(open),
    }
}

fn scan_captures(
    shared: &Shared,
    seen_sessions: &mut HashSet<String>,
    known: &mut HashMap<u32, CaptureSpec>,
) -> CaptureScan {
    let pins = shared.pins.lock().map(|g| g.clone()).unwrap_or_default();
    let route = shared.route_unassigned.load(Ordering::Relaxed);
    let sessions = list_sessions();
    let playing = apps_from_sessions(&sessions);
    let (running, parents) = process_snapshot();
    let mut candidates = Vec::new();
    for hit in &sessions {
        candidates.push(CaptureCandidate {
            pid: hit.pid,
            match_key: hit.match_key.clone(),
            playing: true,
        });
    }
    for (pid, _, key, _) in &running {
        candidates.push(CaptureCandidate {
            pid: *pid,
            match_key: key.clone(),
            playing: false,
        });
    }
    let chosen = capture_plan(&candidates, &pins, route);
    let roots: HashSet<u32> = capture_roots(&chosen, &parents)
        .into_iter()
        .map(|(pid, _)| pid)
        .collect();
    let mut wanted: HashMap<u32, (usize, bool)> = HashMap::new();
    for (pid, channel) in &chosen {
        let root = if roots.contains(pid) { *pid } else { crate::winplan::capture_root_for(*pid, &roots, &parents) };
        // Always capture by root PID with include_tree=true: Firefox/Chrome report sessions on root
        // while audio may be produced by child processes in the tree.
        wanted.entry(root).or_insert((*channel, true));
    }
    // Programs that play only into Boom-Box's own channel speakers are in
    // the mix through those devices already; capturing them too would play
    // them twice. Moving them would undo the user's choice of device.
    wanted.retain(|root, _| !plays_only_into_boombox(*root, &sessions, &parents));
    note_new_sessions(seen_sessions, &sessions, &wanted);
    let mut live = Vec::new();
    let silence = shared.silence_apps.load(Ordering::Relaxed);
    // Apps are moved only onto a device that exists and is neither the
    // headphones nor the cable the microphone plays into; otherwise they would
    // be heard twice, or end up in the microphone.
    let park = {
        let wanted = park_id(shared);
        let headphones = lock_string(&shared.output_device);
        let mic_cable = lock_string(&shared.mic_cable);
        if !wanted.is_empty() && wanted != headphones && wanted != mic_cable && device_exists(&wanted, false) {
            wanted
        } else {
            String::new()
        }
    };
    // The cable notice belongs to refresh_devices, which runs once a second.
    // Clearing it here every scan made the message flash on and off.

    for app in &playing {
        if boombox_engine::is_audio_engine(&app.match_key) {
            continue;
        }
        live.push(app.clone());
    }

    let mut shown: HashSet<u32> = live.iter().filter_map(|app| app.pid).collect();
    for (pid, _, key, name) in &running {
        if !wanted.contains_key(pid) || !shown.insert(*pid) {
            continue;
        }
        live.push(LiveApp {
            index: *pid,
            match_key: key.clone(),
            label: name.clone(),
            binary: name.clone(),
            sink_name: devices::GAME.into(),
            pid: Some(*pid),
            capture_peak: 0.0,
            capture_input: String::new(),
        });
    }
    fill_capture_inputs(&mut live);
    let mut specs = Vec::with_capacity(wanted.len());
    for (pid, (channel, include_tree)) in wanted {
        let found = playing.iter().find(|app| app.pid == Some(pid));
        let named = running.iter().find(|(id, _, _, _)| *id == pid);
        let previous = known.get(&pid);
        let label = found
            .map(|app| app.label.clone())
            .or_else(|| named.map(|(_, _, _, name)| name.clone()))
            .or_else(|| previous.map(|spec| spec.label.clone()))
            .unwrap_or_else(|| format!("pid {pid}"));
        let key = found
            .map(|app| app.match_key.clone())
            .or_else(|| named.map(|(_, _, key, _)| key.clone()))
            .or_else(|| previous.map(|spec| spec.key.clone()))
            .unwrap_or_else(|| label.to_ascii_lowercase());
        let binary = found
            .map(|app| app.binary.clone())
            .or_else(|| previous.map(|spec| spec.binary.clone()))
            .unwrap_or_default();
        let capture_enabled = true;
        // The app and its own child processes only. Climbing to the topmost
        // ancestor used to take in whatever started the app (a shell,
        // Explorer, even Boom-Box) and move all of it.
        let members = park_members(pid, &parents, std::process::id());
        let mut host = previous.map(|spec| spec.host.clone()).unwrap_or_default();
        let muted = apply_host(pid, &members, &mut host, silence, &park);
        // Only play the captured audio when the raw path is actually suppressed.
        // Otherwise the app would be heard twice: once directly and once through
        // the mix, which is the phasey echo this routing used to produce.
        let processed_enabled = silence && muted;
        specs.push(CaptureSpec {
            pid,
            channel,
            key,
            label,
            binary,
            capture_enabled,
            processed_enabled,
            include_tree,
            host,
        });
    }
    log_firefox_sessions(&sessions);
    CaptureScan {
        wanted: specs,
        live,
    }
}

/// True when every live audio session of `root`'s process tree is on one of
/// Boom-Box's channel speakers (Game, Chat, Media, Aux).
fn plays_only_into_boombox(root: u32, sessions: &[SessionHit], parents: &HashMap<u32, u32>) -> bool {
    let members: HashSet<u32> = process_tree_members(root, parents).into_iter().chain([root]).collect();
    // State 3 is "expired": a stream that is gone.
    let mut live = sessions.iter().filter(|hit| members.contains(&hit.pid) && hit.state != 3).peekable();
    live.peek().is_some() && live.all(|hit| vdev::is_channel_speaker(&hit.device))
}

fn start_capture(spec: CaptureSpec) -> Capture {
    let (mut producer, consumer) = RingBuffer::<f32>::new(16_384);
    // Only enough silence to prime the clock buffer (2 ms). The old 4096-frame
    // prefill put ~85 ms of dead air in front of every newly opened app.
    let prefill = vec![0.0f32; 96 * 2];
    let _ = producer.push_entire_slice(&prefill);
    let stop = Arc::new(AtomicBool::new(true));
    let discontinuity = Arc::new(AtomicBool::new(false));
    let last_packet_ms = Arc::new(AtomicU64::new(now_ms()));
    let thread = if spec.capture_enabled {
        let stop_thread = Arc::clone(&stop);
        let discontinuity_thread = Arc::clone(&discontinuity);
        let packet_ms = Arc::clone(&last_packet_ms);
        let include_tree = spec.include_tree;
        thread::Builder::new()
            .name(format!("boombox-cap-{}", spec.pid))
            .spawn(move || {
                capture_process(
                    spec.pid,
                    producer,
                    stop_thread,
                    include_tree,
                    discontinuity_thread,
                    packet_ms,
                )
            })
            .ok()
    } else {
        None
    };
    log::info!(
        "{} {} (pid {}) onto channel {} [include_tree]",
        if spec.capture_enabled {
            "capturing"
        } else {
            "routing"
        },
        spec.label,
        spec.pid,
        spec.channel
    );
    Capture {
        pid: spec.pid,
        stop,
        discontinuity,
        last_packet_ms,
        thread,
        // Process loopback delivers 10 ms packets, an app's rate was measured
        // up to 1.7% off the headphones', and a virtual device sometimes leaves
        // a 30 ms hole. The level is taken before a 480-frame read; see
        // APP_CUSHION_FRAMES for the sizes. A 5 ms cushion and a 0.25%
        // correction ran dry 1-3 times a second, heard as crackle.
        consumer: ClockBuffer::new(consumer, true)
            .with_target(APP_CUSHION_FRAMES)
            .with_adaptive_target(APP_CUSHION_MIN_FRAMES, APP_CUSHION_MAX_FRAMES)
            .with_max_drift(0.02),
        capture_enabled: spec.capture_enabled,
        processed_enabled: spec.processed_enabled,
        was_processed: spec.processed_enabled,
        channel: spec.channel,
        host: spec.host,
        capture_peak: 0.0,
    }
}

struct MmcssGuard(*mut std::ffi::c_void);
impl Drop for MmcssGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            #[link(name = "avrt", kind = "raw-dylib")]
            extern "system" { fn AvRevertMmThreadCharacteristics(handle: *mut std::ffi::c_void) -> i32; }
            unsafe { let _ = AvRevertMmThreadCharacteristics(self.0); }
        }
    }
}

fn boost_audio_thread() -> MmcssGuard {
    #[link(name = "avrt", kind = "raw-dylib")]
    extern "system" {
        fn AvSetMmThreadCharacteristicsW(
            task: *const u16,
            index: *mut u32,
        ) -> *mut std::ffi::c_void;
    }
    use windows::Win32::System::Threading::{GetCurrentThread, GetThreadPriority};
    let name: Vec<u16> = "Pro Audio".encode_utf16().chain(std::iter::once(0)).collect();
    let mut index = 0u32;
    let handle = unsafe { AvSetMmThreadCharacteristicsW(name.as_ptr(), &mut index) };
    if handle.is_null() {
        log::warn!("MMCSS Pro Audio registration failed");
    } else {
        let prio = unsafe { GetThreadPriority(GetCurrentThread()) };
        log::info!("MMCSS Pro Audio active (task_index={index}, thread_priority={prio})");
    }
    MmcssGuard(handle)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn capture_process(
    pid: u32,
    mut producer: Producer<f32>,
    stop: Arc<AtomicBool>,
    include_tree: bool,
    discontinuity: Arc<AtomicBool>,
    last_packet_ms: Arc<AtomicU64>,
) {
    let _mmcss = boost_audio_thread();
    let _ = wasapi::initialize_mta();
    let client = match open_loopback(pid, include_tree) {
        Ok(client) => client,
        Err(err) => {
            log::warn!("could not capture process {pid}: {err}");
            return;
        }
    };
    log::info!("process loopback open for pid {pid} include_tree={include_tree}");
    let (mut audio, capture, event) = client;
    let mut pending = VecDeque::new();
    let mut incoming = Vec::new();
    let mut bytes = Vec::new();
    let (mut late_packets, mut worst_gap, mut late_report) = (0u32, 0u64, Instant::now());
    while stop.load(Ordering::Relaxed) {
        let _timed_out = event.wait_for_event(200).is_err();
        loop {
            if !stop.load(Ordering::Relaxed) {
                break;
            }
            let next = capture.get_next_packet_size();
            let frames = match next {
                Ok(Some(frames)) => frames,
                _ => break,
            };
            if frames == 0 {
                break;
            }
            bytes.resize(frames as usize * 8, 0);
            let Ok((got, info)) = capture.read_from_device(&mut bytes) else {
                break;
            };
            if info.flags.data_discontinuity {
                pending.clear();
                discontinuity.store(true, Ordering::Relaxed);
                static DISC: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs();
                let prev = DISC.load(Ordering::Relaxed);
                if now.saturating_sub(prev) >= 2 && DISC.compare_exchange(prev, now, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
                    log::warn!("capture discontinuity for pid {pid}");
                }
                continue;
            }
            let nowp = now_ms();
            let gap = nowp.saturating_sub(last_packet_ms.load(Ordering::Relaxed));
            if (25..1000).contains(&gap) {
                late_packets += 1;
                worst_gap = worst_gap.max(gap);
            }
            if late_report.elapsed() >= Duration::from_secs(5) {
                if late_packets > 0 {
                    log::debug!("capture pid {pid}: {late_packets} packets over 25 ms apart in 5 s (worst {worst_gap} ms)");
                }
                late_packets = 0;
                worst_gap = 0;
                late_report = Instant::now();
            }
            let samples = (got as usize) * 2;
            incoming.clear();
            incoming.reserve(samples);
            for chunk in bytes[..samples * 4].chunks_exact(4) {
                let sample = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                incoming.push(if sample.is_finite() { sample } else { 0.0 });
            }
            last_packet_ms.store(nowp, Ordering::Relaxed);
            push_pending(&mut pending, &incoming, &mut producer);
        }
        let _ = &mut audio;
    }
    let _ = audio.stop_stream();
}

fn open_loopback(
    pid: u32,
    include_tree: bool,
) -> Result<(AudioClient, AudioCaptureClient, wasapi::Handle), String> {
    let mut client =
        AudioClient::new_application_loopback_client(pid, include_tree).map_err(|err| err.to_string())?;
    let format = WaveFormat::new(32, 32, SampleType::Float, 48_000, 2, None);
    let mode = StreamMode::EventsShared {
        autoconvert: true,
        buffer_duration_hns: 200_000,
    };
    client
        .initialize_client(&format, Direction::Capture, mode, None)
        .map_err(|err| err.to_string())?;
    let event = client
        .set_get_eventhandle()
        .map_err(|err| err.to_string())?;
    let capture = client
        .get_audiocaptureclient()
        .map_err(|err| err.to_string())?;
    log::info!("loopback format pid={pid}: 48000Hz 2ch float32 (autoconvert+src_default_quality)");
    client.start_stream().map_err(|err| err.to_string())?;
    Ok((client, capture, event))
}

fn open_render(device_id: &str) -> Result<RenderOutput, String> {
    open_render_with(device_id, 100_000)
}

/// `buffer_hns` is the device buffer in 100 ns units. The virtual cable gets a
/// larger one than the headphones so it can ride out clock drift.
fn open_render_with(device_id: &str, buffer_hns: i64) -> Result<RenderOutput, String> {
    let _ = wasapi::initialize_mta();
    let enumerator = DeviceEnumerator::new().map_err(|err| err.to_string())?;
    let device = if device_id.is_empty() {
        enumerator
            .get_default_device(Direction::Render)
            .map_err(|err| err.to_string())?
    } else {
        enumerator
            .get_device(device_id)
            .map_err(|err| err.to_string())?
    };
    let name = device.get_friendlyname().unwrap_or_else(|_| "<unknown>".into());
    let mut client = device.get_iaudioclient().map_err(|err| err.to_string())?;
    let format = WaveFormat::new(32, 32, SampleType::Float, 48_000, 2, None);
    let mode = StreamMode::EventsShared {
        autoconvert: true,
        buffer_duration_hns: buffer_hns,
    };
    client
        .initialize_client(&format, Direction::Render, mode, None)
        .map_err(|err| err.to_string())?;
    let event = client
        .set_get_eventhandle()
        .map_err(|err| err.to_string())?;
    let render = client
        .get_audiorenderclient()
        .map_err(|err| err.to_string())?;
    let buffer_frames = client.get_buffer_size().map_err(|err| err.to_string())?;
    let period_frames = client
        .get_current_shared_mode_engine_period()
        .map(|(_, frames)| frames)
        .or_else(|_| client.get_device_period().map(|(default_hns, _)| ((default_hns.max(0) as u32 / 10_000) * 48).max(1)))
        .unwrap_or(480);
    let target_frames = render_target_frames(buffer_frames, period_frames, RENDER_TARGET_MS);
    let silence = vec![0u8; target_frames as usize * 8];
    render
        .write_to_device(&silence, None)
        .map_err(|err| err.to_string())?;
    client.start_stream().map_err(|err| err.to_string())?;
    log::info!(
        "render opened: {name} buf={} ({:.1}ms) period={} ({:.2}ms) target={} ({:.2}ms)",
        buffer_frames,
        buffer_frames as f32 / 48.0,
        period_frames,
        period_frames as f32 / 48.0,
        target_frames,
        target_frames as f32 / 48.0,
    );
    Ok(RenderOutput {
        client,
        render,
        event: Some(event),
        buffer_frames,
        target_frames,
    })
}

fn fill_capture_inputs(apps: &mut [LiveApp]) {
    if apps.is_empty() {
        return;
    }
    let Ok(enumerator) = DeviceEnumerator::new() else {
        return;
    };
    let Ok(collection) = enumerator.get_device_collection(Direction::Capture) else {
        return;
    };
    let Ok(count) = collection.get_nbr_devices() else {
        return;
    };
    let mut by_pid: HashMap<u32, String> = HashMap::new();
    for index in 0..count {
        let Ok(device) = collection.get_device_at_index(index) else {
            continue;
        };
        let name = device.get_friendlyname().unwrap_or_default();
        let Ok(manager) = device.get_iaudiosessionmanager() else {
            continue;
        };
        let Ok(sessions) = manager.get_audiosessionenumerator() else {
            continue;
        };
        let Ok(session_count) = sessions.get_count() else {
            continue;
        };
        for session_index in 0..session_count {
            let Ok(session) = sessions.get_session(session_index) else {
                continue;
            };
            let Ok(pid) = session.get_process_id() else {
                continue;
            };
            if pid != 0 {
                by_pid.entry(pid).or_insert_with(|| name.clone());
            }
        }
    }
    for app in apps {
        if let Some(pid) = app.pid {
            if let Some(name) = by_pid.get(&pid) {
                app.capture_input = name.clone();
            }
        }
    }
}

struct SessionHit {
    pid: u32,
    instance: String,
    device_id: String,
    device: String,
    display: String,
    match_key: String,
    label: String,
    binary: String,
    #[allow(dead_code)]
    active: bool,
    state: u32,
    peak: f32,
}

fn note_new_sessions(
    seen: &mut HashSet<String>,
    hits: &[SessionHit],
    wanted: &HashMap<u32, (usize, bool)>,
) {
    for hit in hits {
        if !wanted.contains_key(&hit.pid) {
            continue;
        }
        let key = if hit.instance.is_empty() {
            format!("{}|{}|{}", hit.pid, hit.device, hit.display)
        } else {
            hit.instance.clone()
        };
        if !seen.insert(key) {
            continue;
        }
        log::info!(
            "new session from {} (pid {}) on {}: {}",
            hit.label,
            hit.pid,
            hit.device,
            hit.display
        );
    }
}

fn log_firefox_sessions(hits: &[SessionHit]) {
    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs();
    let prev = LAST.load(Ordering::Relaxed);
    if now.saturating_sub(prev) < 5 {
        return;
    }
    let mut ff: Vec<&SessionHit> = hits.iter().filter(|h| {
        let l = h.label.to_ascii_lowercase();
        let b = h.binary.to_ascii_lowercase();
        l.contains("firefox") || b.contains("firefox") || l.contains("discord") || b.contains("discord") || l.contains("elitedangerous") || b.contains("elitedangerous")
    }).collect();
    if ff.is_empty() { return; }
    LAST.store(now, Ordering::Relaxed);
    ff.sort_by_key(|h| (h.pid, h.device_id.clone()));
    for h in ff {
        let state_name = match h.state {
            1 => "Active",
            2 => "Inactive",
            3 => "Expired",
            _ => "Unknown",
        };
        log::info!(
            "session pid={} state={} peak={:.3} device_id={} device={} display={} label={} bin={}",
            h.pid, state_name, h.peak, h.device_id, h.device, h.display, h.label, h.binary
        );
    }
}

fn list_sessions() -> Vec<SessionHit> {
    let names: HashMap<String, String> = list_endpoints(Direction::Render)
        .into_iter()
        .map(|device| (device.name, device.description))
        .collect();
    let our = std::process::id();
    let mut hits = Vec::new();
    for session in policy::list_sessions() {
        if session.pid == 0 || session.pid == our {
            continue;
        }
        let binary = process_image(session.pid).unwrap_or_default();
        let label = if session.display.trim().is_empty() {
            file_name(&binary)
        } else {
            session.display.clone()
        };
        if label.is_empty() || is_system_noise_label(&label) || is_system_noise_label(&session.display) {
            continue;
        }
        let match_key = match_key_for(&binary, &label);
        if boombox_engine::is_audio_engine(&match_key) {
            continue;
        }
        hits.push(SessionHit {
            pid: session.pid,
            instance: session.instance,
            device_id: session.device_id.clone(),
            device: names
                .get(&session.device_id)
                .cloned()
                .unwrap_or_else(|| session.device_id.clone()),
            display: session.display,
            match_key,
            label,
            binary,
            active: session.active,
            state: session.state,
            peak: session.peak,
        });
    }
    hits
}

fn apps_from_sessions(hits: &[SessionHit]) -> Vec<LiveApp> {
    let mut apps = Vec::new();
    let mut seen = HashSet::new();
    for hit in hits {
        if !seen.insert(hit.pid) {
            continue;
        }
        apps.push(LiveApp {
            index: hit.pid,
            match_key: hit.match_key.clone(),
            label: hit.label.clone(),
            binary: hit.binary.clone(),
            sink_name: devices::GAME.into(),
            pid: Some(hit.pid),
            capture_peak: 0.0,
            capture_input: String::new(),
        });
    }
    apps
}

fn process_snapshot() -> (Vec<(u32, u32, String, String)>, HashMap<u32, u32>) {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    let mut chat = Vec::new();
    let mut parents = HashMap::new();
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return (chat, parents);
        };
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(snap, &mut entry).is_ok() {
            loop {
                let end = entry
                    .szExeFile
                    .iter()
                    .position(|unit| *unit == 0)
                    .unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..end]);
                let key = match_key_for(&name, &name);
                let pid = entry.th32ProcessID;
                if pid != 0 {
                    parents.insert(pid, entry.th32ParentProcessID);
                    if pid != std::process::id()
                        && boombox_engine::is_chat_app(&key)
                        && !boombox_engine::is_audio_engine(&key)
                    {
                        chat.push((pid, entry.th32ParentProcessID, key, file_name(&name)));
                    }
                }
                if Process32NextW(snap, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    (chat, parents)
}

fn capture_mic(
    device: &str,
    mut producer: Producer<f32>,
    stop: Arc<AtomicBool>,
    discontinuity: Arc<AtomicBool>,
    last_packet_ms: Arc<AtomicU64>,
) {
    let _mmcss = boost_audio_thread();
    let _ = wasapi::initialize_mta();
    let client = match open_input(device) {
        Ok(client) => client,
        Err(err) => {
            log::warn!("could not open the microphone: {err}");
            return;
        }
    };
    log::info!(
        "microphone open ({})",
        if device.is_empty() {
            "default".to_string()
        } else {
            device.to_string()
        }
    );
    let (mut audio, capture, event) = client;
    let mut pending = VecDeque::new();
    let mut incoming = Vec::new();
    let mut bytes = Vec::new();
    while stop.load(Ordering::Relaxed) {
        let _timed_out = event.wait_for_event(200).is_err();
        loop {
            if !stop.load(Ordering::Relaxed) {
                break;
            }
            let next = capture.get_next_packet_size();
            let frames = match next {
                Ok(Some(frames)) => frames,
                _ => break,
            };
            if frames == 0 {
                break;
            }
            bytes.resize(frames as usize * 8, 0);
            let Ok((got, info)) = capture.read_from_device(&mut bytes) else {
                break;
            };
            if info.flags.data_discontinuity {
                pending.clear();
                discontinuity.store(true, Ordering::Relaxed);
                static DISC: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs();
                let prev = DISC.load(Ordering::Relaxed);
                if now.saturating_sub(prev) >= 2 && DISC.compare_exchange(prev, now, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
                    log::warn!("microphone capture discontinuity");
                }
                continue;
            }
            let samples = (got as usize) * 2;
            incoming.clear();
            incoming.reserve(samples);
            for chunk in bytes[..samples * 4].chunks_exact(4) {
                let sample = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                incoming.push(if sample.is_finite() { sample } else { 0.0 });
            }
            last_packet_ms.store(now_ms(), Ordering::Relaxed);
            push_pending(&mut pending, &incoming, &mut producer);
        }
        let _ = &mut audio;
    }
    let _ = audio.stop_stream();
}

/// The saved device, or the Windows default when it no longer exists. Windows
/// gives a headset a new id when it is re-paired or moved to another port,
/// and the picker then shows "Default", so that is what should play.
fn saved_or_default(
    enumerator: &DeviceEnumerator,
    device_id: &str,
    direction: Direction,
) -> Result<wasapi::Device, String> {
    if !device_id.is_empty() {
        match enumerator.get_device(device_id) {
            Ok(device) => return Ok(device),
            Err(err) => log::warn!(
                "saved {} {device_id} is gone ({err}); using the Windows default",
                if direction == Direction::Capture { "microphone" } else { "output" }
            ),
        }
    }
    enumerator
        .get_default_device(direction)
        .map_err(|err| err.to_string())
}

fn open_input(
    device_id: &str,
) -> Result<(AudioClient, AudioCaptureClient, wasapi::Handle), String> {
    let enumerator = DeviceEnumerator::new().map_err(|err| err.to_string())?;
    let device = saved_or_default(&enumerator, device_id, Direction::Capture)?;
    // Never listen to the virtual cable Boom-Box itself writes to.
    let device = if device
        .get_friendlyname()
        .map(|name| looks_like_user_cable(&name))
        .unwrap_or(false)
    {
        log::warn!("the chosen input is the virtual cable; using the first real microphone");
        match list_endpoints(Direction::Capture).into_iter().find(|candidate| {
            !looks_like_user_cable(&candidate.description) && !looks_like_user_cable(&candidate.name)
        }) {
            Some(real) => enumerator
                .get_device(&real.name)
                .map_err(|err| err.to_string())?,
            None => device,
        }
    } else {
        device
    };
    let mut client = device.get_iaudioclient().map_err(|err| err.to_string())?;
    let format = WaveFormat::new(32, 32, SampleType::Float, 48_000, 2, None);
    let mode = StreamMode::EventsShared {
        autoconvert: true,
        buffer_duration_hns: 200_000,
    };
    client
        .initialize_client(&format, Direction::Capture, mode, None)
        .map_err(|err| err.to_string())?;
    let event = client
        .set_get_eventhandle()
        .map_err(|err| err.to_string())?;
    let capture = client
        .get_audiocaptureclient()
        .map_err(|err| err.to_string())?;
    log::info!("input format device={} 48000Hz 2ch float32 (autoconvert+src_default_quality)", if device_id.is_empty() { "default" } else { device_id });
    client.start_stream().map_err(|err| err.to_string())?;
    Ok((client, capture, event))
}

fn capture_echo_ref(
    device: &str,
    mut producer: Producer<f32>,
    stop: Arc<AtomicBool>,
    discontinuity: Arc<AtomicBool>,
    last_packet_ms: Arc<AtomicU64>,
) {
    let _mmcss = boost_audio_thread();
    let _ = wasapi::initialize_mta();
    let client = match open_echo_ref(device) {
        Ok(client) => client,
        Err(err) => {
            log::warn!("could not open headset echo reference: {err}");
            return;
        }
    };
    log::info!("headset echo reference open ({})", if device.is_empty() { "default".to_string() } else { device.to_string() });
    let (mut audio, capture, event) = client;
    let mut pending = VecDeque::new();
    let mut incoming = Vec::new();
    let mut bytes = Vec::new();
    while stop.load(Ordering::Relaxed) {
        let _ = event.wait_for_event(200);
        loop {
            if !stop.load(Ordering::Relaxed) {
                break;
            }
            let frames = match capture.get_next_packet_size() {
                Ok(Some(frames)) => frames,
                _ => break,
            };
            if frames == 0 {
                break;
            }
            bytes.resize(frames as usize * 8, 0);
            let Ok((got, info)) = capture.read_from_device(&mut bytes) else {
                break;
            };
            if info.flags.data_discontinuity {
                pending.clear();
                discontinuity.store(true, Ordering::Relaxed);
                continue;
            }
            let samples = (got as usize) * 2;
            incoming.clear();
            incoming.reserve(samples);
            for chunk in bytes[..samples * 4].chunks_exact(4) {
                let sample = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                incoming.push(if sample.is_finite() { sample } else { 0.0 });
            }
            last_packet_ms.store(now_ms(), Ordering::Relaxed);
            push_pending(&mut pending, &incoming, &mut producer);
        }
        let _ = &mut audio;
    }
    let _ = audio.stop_stream();
}

fn open_echo_ref(device_id: &str) -> Result<(AudioClient, AudioCaptureClient, wasapi::Handle), String> {
    let enumerator = DeviceEnumerator::new().map_err(|err| err.to_string())?;
    let device = saved_or_default(&enumerator, device_id, Direction::Render)?;
    let mut client = device.get_iaudioclient().map_err(|err| err.to_string())?;
    let format = WaveFormat::new(32, 32, SampleType::Float, 48_000, 2, None);
    let mode = StreamMode::EventsShared {
        autoconvert: true,
        buffer_duration_hns: 100_000,
    };
    // Render endpoint + capture direction is WASAPI loopback.
    client
        .initialize_client(&format, Direction::Capture, mode, None)
        .map_err(|err| err.to_string())?;
    let event = client
        .set_get_eventhandle()
        .map_err(|err| err.to_string())?;
    let capture = client
        .get_audiocaptureclient()
        .map_err(|err| err.to_string())?;
    client.start_stream().map_err(|err| err.to_string())?;
    Ok((client, capture, event))
}

fn refresh_devices(shared: &Shared, previous: &mut String) {
    let outputs = list_endpoints(Direction::Render);
    let inputs = list_endpoints(Direction::Capture);
    let signature = format!(
        "out=[{}] in=[{}]",
        outputs
            .iter()
            .map(|device| device.description.as_str())
            .collect::<Vec<_>>()
            .join(", "),
        inputs
            .iter()
            .map(|device| device.description.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    );
    if signature != *previous {
        log::info!("audio devices: {signature}");
        *previous = signature;
        shared.control_epoch.fetch_add(1, Ordering::Relaxed);
    }
    let cable = outputs.iter().any(|device| {
        looks_like_user_cable(&device.description) || looks_like_user_cable(&device.name)
    });
    if let Ok(mut slot) = shared.outputs.lock() {
        *slot = outputs;
    }
    if let Ok(mut slot) = shared.inputs.lock() {
        // The virtual cable is where Boom-Box sends the cleaned mic. Picking it as
        // the input would listen to itself and hear nothing.
        *slot = inputs
            .into_iter()
            .filter(|device| {
                !looks_like_user_cable(&device.description) && !looks_like_user_cable(&device.name)
            })
            .collect();
    }
    if let Ok(mut warning) = shared.warning.lock() {
        let current = warning.clone();
        if cable {
            *warning = Some(
                "A virtual cable is installed. You can send the cleaned microphone to it.".into(),
            );
        } else if current
            .as_deref()
            .is_some_and(|text| text.contains("virtual cable"))
        {
            *warning = None;
        }
    }
}

fn list_endpoints(direction: Direction) -> Vec<AudioDevice> {
    if wasapi::initialize_mta().is_err() {
        return Vec::new();
    }
    let Ok(enumerator) = DeviceEnumerator::new() else {
        return Vec::new();
    };
    let Ok(collection) = enumerator.get_device_collection(direction) else {
        return Vec::new();
    };
    let Ok(count) = collection.get_nbr_devices() else {
        return Vec::new();
    };
    let mut devices = Vec::new();
    for index in 0..count {
        let Ok(device) = collection.get_device_at_index(index) else {
            continue;
        };
        let Ok(id) = device.get_id() else { continue };
        let description = device.get_friendlyname().unwrap_or_else(|_| id.clone());
        devices.push(AudioDevice {
            name: id,
            description,
        });
    }
    devices
}

fn process_image(pid: u32) -> Option<String> {
    use windows::core::PWSTR;
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buffer = [0u16; 1024];
        let mut length = buffer.len() as u32;
        let ok = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buffer.as_mut_ptr()),
            &mut length,
        );
        let _ = CloseHandle(handle);
        ok.ok()?;
        Some(String::from_utf16_lossy(&buffer[..length as usize]))
    }
}

fn file_name(path: &str) -> String {
    path.rsplit(['\\', '/']).next().unwrap_or(path).to_string()
}

fn is_system_noise_label(label: &str) -> bool {
    let l = label.trim();
    if l.is_empty() { return false; }
    let lower = l.to_ascii_lowercase();
    lower.starts_with("@%systemroot%")
        || lower.contains("\\audiosrv.dll")
        || lower.contains("audiosrv.dll,-202")
        || lower == "system sounds"
        || lower == "windows system sounds"
}

#[inline(always)]
fn soft_limit(sample: f32) -> f32 {
    // Transparent below -0.18 dBFS (~0.98), then smoothly saturates toward +/-1.0.
    let threshold = 0.98_f32;
    let abs = sample.abs();
    if abs <= threshold {
        sample
    } else {
        let excess = abs - threshold;
        let headroom = 1.0 - threshold; // 0.02
        let compressed = threshold + headroom * (excess / (excess + headroom));
        sample.signum() * compressed
    }
}

fn f32_bytes_into(samples: &[f32], bytes: &mut Vec<u8>) {
    bytes.clear();
    bytes.reserve(samples.len() * 4);
    for sample in samples {
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
}

fn write_extra(
    extras: &mut HashMap<String, Option<RenderOutput>>,
    id: &str,
    samples: &[f32],
    bytes: &mut Vec<u8>,
) {
    let slot = extras
        .entry(id.to_string())
        .or_insert_with(|| match open_render(id) {
            Ok(client) => {
                log::info!("playing sidetone to {id}");
                Some(client)
            }
            Err(err) => {
                log::warn!("could not open sidetone output {id}: {err}");
                None
            }
        });
    if let Some(output) = slot {
        f32_bytes_into(samples, bytes);
        if output.render.write_to_device(bytes, None).is_err() {
            log::warn!("could not write sidetone to {id}");
            *slot = None;
        }
    }
}

/// The stream mix's own output. It runs for hours against another device's
/// clock, so a block is skipped when the device has no room instead of
/// failing, and a device that failed is retried every few seconds.
#[derive(Default)]
struct StreamOutput {
    id: String,
    output: Option<RenderOutput>,
    retry_at: Option<Instant>,
    skipped: u64,
}

impl StreamOutput {
    fn write(&mut self, id: &str, samples: &[f32], bytes: &mut Vec<u8>) {
        if id != self.id {
            if !self.id.is_empty() {
                log::info!("stopped the stream mix output {}", self.id);
            }
            self.id = id.to_string();
            self.output = None;
            self.retry_at = None;
            self.skipped = 0;
        }
        if self.id.is_empty() {
            return;
        }
        if self.output.is_none() {
            if self.retry_at.is_some_and(|at| Instant::now() < at) {
                return;
            }
            // A larger buffer than the headphones', to ride out the two clocks.
            match open_render_with(&self.id, 400_000) {
                Ok(output) => {
                    log::info!("playing the stream mix to {}", self.id);
                    self.output = Some(output);
                    self.retry_at = None;
                }
                Err(err) => {
                    log::warn!("could not open the stream mix output {}: {err}", self.id);
                    self.retry_at = Some(Instant::now() + Duration::from_secs(5));
                    return;
                }
            }
        }
        let Some(output) = self.output.as_mut() else { return };
        let frames = (samples.len() / 2) as u32;
        let space = output.client.get_available_space_in_frames().unwrap_or(0);
        if space < frames {
            // The device is behind: drop this block rather than block the mix.
            self.skipped += 1;
            if self.skipped % 500 == 1 {
                log::debug!("stream mix output full, skipped {} blocks", self.skipped);
            }
            return;
        }
        f32_bytes_into(samples, bytes);
        if output.render.write_to_device(bytes, None).is_err() {
            log::warn!("could not write the stream mix to {}; retrying in 5 s", self.id);
            self.output = None;
            self.retry_at = Some(Instant::now() + Duration::from_secs(5));
        }
    }
}

fn write_channel_outputs(
    extras: &mut HashMap<String, Option<RenderOutput>>,
    outputs: &[String; 4],
    playback: &str,
    keep: &str,
    mixer: &Mixer,
    block: usize,
    headphones: &mut [f32],
    failed: &mut HashSet<String>,
    buckets: &mut HashMap<String, Vec<f32>>,
    bytes: &mut Vec<u8>,
) {
    for bucket in buckets.values_mut() {
        bucket.resize(block, 0.0);
        bucket.fill(0.0);
    }
    buckets.retain(|id, _| outputs.iter().any(|dest| dest == id));
    for index in 0..4 {
        let dest = &outputs[index];
        if dest.is_empty() || dest == playback || mixer.route_main[index] {
            continue;
        }
        let samples = mixer
            .channel_out
            .get(index)
            .map(|buffer| buffer.get(..block).unwrap_or(buffer))
            .unwrap_or(&[]);
        let bucket = buckets
            .entry(dest.clone())
            .or_insert_with(|| vec![0.0; block]);
        for (dst, sample) in bucket.iter_mut().zip(samples) {
            *dst += *sample;
        }
    }
    extras.retain(|id, _| buckets.contains_key(id) || id == keep);
    for (id, samples) in buckets {
        limit_samples(samples);
        if failed.contains(id) {
            add_to_headphones(headphones, samples);
            continue;
        }
        let slot = extras
            .entry(id.clone())
            .or_insert_with(|| match open_render(id) {
                Ok(client) => {
                    log::info!("playing a channel to {id}");
                    Some(client)
                }
                Err(err) => {
                    log::warn!("could not open channel output {id}: {err}");
                    None
                }
            });
        let mut failed_now = slot.is_none();
        if let Some(output) = slot {
            let space = output.client.get_available_space_in_frames().unwrap_or(0);
            if space >= block as u32 / 2 {
                f32_bytes_into(samples, bytes);
                if output.render.write_to_device(bytes, None).is_err() {
                    log::warn!("could not write a channel to {id}");
                    *slot = None;
                    failed_now = true;
                }
            } else {
                f32_bytes_into(samples, bytes);
                if output.render.write_to_device(bytes, None).is_err() {
                    log::warn!("could not write a channel to {id}");
                    *slot = None;
                    failed_now = true;
                }
            }
        }
        if failed_now {
            if failed.insert(id.clone()) {
                log::warn!("channel output {id} failed; using the headphone mix");
            }
            add_to_headphones(headphones, samples);
        }
    }
}

fn add_to_headphones(headphones: &mut [f32], samples: &[f32]) {
    for (headphone, sample) in headphones.iter_mut().zip(samples) {
        *headphone += *sample;
    }
}

fn mix_sidetone(headphones: &mut [f32], mic_out: &[f32], gain: f32) {
    for (headphone, mic_sample) in headphones.iter_mut().zip(mic_out) {
        *headphone += *mic_sample * gain;
    }
}

/// Tiny fixed-cost filter for raw sidetone. It never looks ahead and never
/// applies a gate, so quiet speech is audible immediately.
#[derive(Default)]
struct SidetoneFilter {
    x: f32,
    y: f32,
}

impl SidetoneFilter {
    fn render(
        &mut self,
        output: &mut [f32],
        mic: &[f32],
        gain: f32,
        input_gain: f32,
        highpass: bool,
    ) {
        for (dst, src) in output.iter_mut().zip(mic) {
            let mut sample = *src * input_gain;
            if highpass {
                self.y = 0.97 * (self.y + sample - self.x);
                self.x = sample;
                sample = self.y;
            }
            *dst = sample * gain;
        }
        limit_samples(output);
    }
}

fn peak_of(samples: &[f32]) -> f32 {
    samples.iter().copied().map(f32::abs).fold(0.0, f32::max)
}

fn rms_of(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    (samples.iter().map(|s| *s as f64 * *s as f64).sum::<f64>() / samples.len() as f64).sqrt()
        as f32
}

fn limit_samples(samples: &mut [f32]) {
    const CEILING: f32 = 0.98;
    for sample in samples {
        *sample = if sample.is_finite() {
            CEILING * (*sample / CEILING).tanh()
        } else {
            0.0
        };
    }
}

fn diagnostic(shared: &Shared) -> String {
    let apps = shared.apps.lock().map(|g| g.clone()).unwrap_or_default();
    let detail = if apps.is_empty() {
        "no programs".to_string()
    } else {
        apps.iter()
            .map(|app| {
                let pid = app.pid.map(|p| p.to_string()).unwrap_or_else(|| "?".into());
                format!("{}#{} {:.0}%", app.label, pid, app.capture_peak * 100.0)
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    let loudest = apps.iter().map(|app| app.capture_peak).fold(0.0, f32::max);
    let channels: [f32; 4] =
        std::array::from_fn(|index| load_f32(shared.channel_peak[index].load(Ordering::Relaxed)));
    format!(
        "captured {detail} (peak {:.0}%) · after fader game {:.0}% chat {:.0}% media {:.0}% aux {:.0}% · mix {:.0}%",
        loudest * 100.0,
        channels[0] * 100.0,
        channels[1] * 100.0,
        channels[2] * 100.0,
        channels[3] * 100.0,
        load_f32(shared.headphone_peak.load(Ordering::Relaxed)) * 100.0,
    )
}

/// Removes a running program's own default playback device, so it follows
/// the Windows default again.
pub fn clear_app_device(pid: u32) -> Result<(), String> {
    policy::set_process_render_device(pid, None)
}

fn sync_windows_default(shared: &Shared, applied: &mut bool) {
    let want = shared.make_default.load(Ordering::Relaxed);
    let mix_only = shared.silence_apps.load(Ordering::Relaxed);
    let sink = park_id(shared);
    let playback = lock_string(&shared.playback_id);
    let playback = if playback.is_empty() {
        current_default(false, wasapi::Role::Multimedia).unwrap_or_default()
    } else {
        playback
    };
    let valid = !sink.is_empty() && sink != playback;
    if !want || !mix_only || !valid {
        if *applied {
            restore_windows_defaults(shared);
            for slot in [
                &shared.saved_console,
                &shared.saved_multimedia,
                &shared.saved_comms_playback,
                &shared.saved_comms_capture,
                &shared.saved_capture,
            ] {
                if let Ok(mut g) = slot.lock() {
                    g.clear();
                }
            }
            *applied = false;
        }
        return;
    }
    if !*applied {
        remember_defaults(shared);
    }
    let comms_playback = lock_string(&shared.comms_playback_id);
    let comms_playback = if shared.silence_apps.load(Ordering::Relaxed) {
        sink.clone()
    } else if comms_playback.is_empty() {
        playback.clone()
    } else {
        comms_playback
    };
    // When the cleaned microphone goes into a cable, the cable's recording
    // side is the microphone other programs should get, for "Default" as well
    // as for calls. Otherwise only calls are pointed at the input device.
    let cable_mic = programs_mic_id(shared);
    let mic = cable_mic.clone().unwrap_or_else(|| lock_string(&shared.comms_capture_id));
    for (role, want_id) in [(0i32, playback.as_str()), (1i32, playback.as_str())] {
        if !want_id.is_empty() && current_default(false, role_from_i32(role)).as_deref() != Some(want_id) {
            let _ = policy::set_default_endpoint(want_id, role);
        }
    }
    if !comms_playback.is_empty()
        && current_default(false, wasapi::Role::Communications).as_deref()
            != Some(comms_playback.as_str())
    {
        let _ = policy::set_default_endpoint(&comms_playback, 2);
    }
    if !mic.is_empty()
        && current_default(true, wasapi::Role::Communications).as_deref() != Some(mic.as_str())
    {
        let _ = policy::set_default_endpoint(&mic, 2);
    }
    if let Some(cable) = cable_mic.as_deref() {
        for role in [0i32, 1] {
            if current_default(true, role_from_i32(role)).as_deref() != Some(cable) {
                log::info!("default microphone (role {role}) -> the virtual microphone cable {cable}");
                let _ = policy::set_default_endpoint(cable, role);
            }
        }
    }
    *applied = true;
}

/// Where programs are moved to so they are not heard twice: Boom-Box Silent
/// while Boom-Box's own devices are up, else the "Move apps to" device
/// from Settings (for example Voicemeeter Input).
fn park_id(shared: &Shared) -> String {
    let outputs = shared.outputs.lock().map(|devices| devices.clone()).unwrap_or_default();
    boombox_silent_in(shared, &outputs).unwrap_or_else(|| lock_string(&shared.park_device))
}

fn boombox_silent_in(shared: &Shared, outputs: &[AudioDevice]) -> Option<String> {
    if !shared.virtual_devices.load(Ordering::Relaxed) {
        return None;
    }
    let wanted = format!("({})", vdev::SILENT_DEVICE);
    outputs
        .iter()
        .find(|device| device.description.contains(&wanted))
        .map(|device| device.name.clone())
}

/// The recording device other programs should use as the microphone:
/// "Line (Boom-Box Mic)" while Boom-Box's own devices are on, else the
/// recording side of the microphone cable.
fn programs_mic_id(shared: &Shared) -> Option<String> {
    boombox_mic_id(shared).or_else(|| cable_capture_id(shared))
}

fn boombox_mic_id(shared: &Shared) -> Option<String> {
    if !shared.virtual_devices.load(Ordering::Relaxed) {
        return None;
    }
    let wanted = format!("({})", vdev::MIC_DEVICE);
    list_endpoints(Direction::Capture)
        .into_iter()
        .find(|device| device.description.contains(&wanted))
        .map(|device| device.name)
}

/// The recording side of the virtual microphone cable ("CABLE Output" for
/// "CABLE Input"), if one is set and present.
fn cable_capture_id(shared: &Shared) -> Option<String> {
    let cable = lock_string(&shared.mic_cable);
    if cable.is_empty() {
        return None;
    }
    let cable_name = endpoint_name(&cable)?;
    let captures: Vec<(String, String)> = list_endpoints(Direction::Capture)
        .into_iter()
        .map(|device| (device.name, device.description))
        .collect();
    cable_capture_for(&cable_name, &captures).map(str::to_string)
}

fn endpoint_name(id: &str) -> Option<String> {
    DeviceEnumerator::new().ok()?.get_device(id).ok()?.get_friendlyname().ok()
}

/// A recording endpoint that is no real microphone: the virtual microphone
/// cable itself, or a recording side of the silent "Move apps to" device
/// (Voicemeeter's installer makes "Voicemeeter Out B2" the default mic).
/// Never remembered or restored as the user's microphone.
fn not_a_real_mic(id: &str, shared: &Shared) -> bool {
    if id.is_empty() {
        return false;
    }
    if cable_capture_id(shared).as_deref() == Some(id) || boombox_mic_id(shared).as_deref() == Some(id) {
        return true;
    }
    let park = park_id(shared);
    match (endpoint_name(id), endpoint_name(&park)) {
        (Some(mic), Some(park)) => same_adapter(&mic, &park),
        _ => false,
    }
}
fn role_from_i32(role: i32) -> wasapi::Role {
    match role {
        0 => wasapi::Role::Console,
        1 => wasapi::Role::Multimedia,
        _ => wasapi::Role::Communications,
    }
}

fn remember_defaults(shared: &Shared) {
    fn fill(slot: &Mutex<String>, capture: bool, role: wasapi::Role, forbidden: &[&str]) {
        let Ok(mut guard) = slot.lock() else {
            return;
        };
        if guard.is_empty() {
            if let Some(id) = current_default(capture, role) {
                if forbidden.iter().any(|value| *value == id) {
                    return;
                }
                log::info!("remembered the previous Windows default {id}");
                *guard = id;
            }
        }
    }
    let sink = park_id(shared);
    fill(
        &shared.saved_console,
        false,
        wasapi::Role::Console,
        &[sink.as_str()],
    );
    fill(
        &shared.saved_multimedia,
        false,
        wasapi::Role::Multimedia,
        &[sink.as_str()],
    );
    fill(
        &shared.saved_comms_playback,
        false,
        wasapi::Role::Communications,
        &[sink.as_str()],
    );
    for (slot, role) in [
        (&shared.saved_comms_capture, wasapi::Role::Communications),
        (&shared.saved_capture, wasapi::Role::Console),
    ] {
        let current = current_default(true, role).unwrap_or_default();
        if !not_a_real_mic(&current, shared) {
            fill(slot, true, role, &[]);
        }
    }
}

fn restore_windows_defaults(shared: &Shared) {
    let console = lock_string(&shared.saved_console);
    let multimedia = lock_string(&shared.saved_multimedia);
    let comms = lock_string(&shared.saved_comms_playback);
    let mic = lock_string(&shared.saved_comms_capture);
    let sink = park_id(shared);
    let playback = lock_string(&shared.playback_id);
    let playback = if playback.is_empty() {
        current_default(false, wasapi::Role::Multimedia).unwrap_or_default()
    } else {
        playback
    };
    let input = lock_string(&shared.input_device);
    let input = if input.is_empty() {
        current_default(true, wasapi::Role::Communications).unwrap_or_default()
    } else {
        input
    };
    if let Some(id) = restore_id(&console, &playback, &sink, false) {
        let _ = policy::set_default_endpoint(&id, 0);
    }
    if let Some(id) = restore_id(&multimedia, &playback, &sink, false) {
        let _ = policy::set_default_endpoint(&id, 1);
    }
    if let Some(id) = restore_id(&comms, &playback, &sink, false) {
        let _ = policy::set_default_endpoint(&id, 2);
    }
    // A remembered "microphone" that is really the cable or a silent output
    // is not put back; the input device is used instead.
    let real = |id: String| if not_a_real_mic(&id, shared) { String::new() } else { id };
    let mic = real(mic);
    if let Some(id) = restore_id(&mic, &input, &sink, true) {
        let _ = policy::set_default_endpoint(&id, 2);
    }
    let saved_capture = real(lock_string(&shared.saved_capture));
    let current_capture = current_default(true, wasapi::Role::Console).unwrap_or_default();
    if !saved_capture.is_empty() || not_a_real_mic(&current_capture, shared) {
        if let Some(id) = restore_id(&saved_capture, &input, &sink, true) {
            let _ = policy::set_default_endpoint(&id, 0);
            let _ = policy::set_default_endpoint(&id, 1);
        }
    }
    log::info!("restored the previous Windows default devices");
}

fn restore_id(saved: &str, fallback: &str, sink: &str, capture: bool) -> Option<String> {
    let candidate = if saved.is_empty() || saved == sink || !device_exists(saved, capture) {
        fallback
    } else {
        saved
    };
    if candidate.is_empty() || candidate == sink || !device_exists(candidate, capture) {
        None
    } else {
        Some(candidate.to_string())
    }
}

fn device_exists(id: &str, _capture: bool) -> bool {
    if id.is_empty() {
        return false;
    }
    let Ok(enumerator) = DeviceEnumerator::new() else {
        return false;
    };
    enumerator.get_device(id).is_ok()
}

fn current_default(capture: bool, role: wasapi::Role) -> Option<String> {
    let enumerator = DeviceEnumerator::new().ok()?;
    let direction = if capture {
        Direction::Capture
    } else {
        Direction::Render
    };
    enumerator
        .get_default_device_for_role(direction, role)
        .ok()?
        .get_id()
        .ok()
}

fn set_status(shared: &Shared, text: &str) {
    if let Ok(mut slot) = shared.status.lock() {
        *slot = text.to_string();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_starts_quietly_and_survives_spaces_in_the_path() {
        let exe = std::path::Path::new(r"C:\Program Files\Boom Box\boom-box.exe");
        assert_eq!(login_command(exe), r#""C:\Program Files\Boom Box\boom-box.exe" --background"#);
    }

    #[test]
    fn audio_buffers_resize_for_partial_render_blocks() {
        let mut buffers = AudioBuffers::new(BLOCK_FRAMES * 2);
        buffers.resize(448);
        assert!(buffers.inputs.iter().all(|buffer| buffer.len() == 448));
        assert_eq!(buffers.chunk.len(), 448);
        assert_eq!(buffers.mic.len(), 448);
        assert_eq!(buffers.headphones.len(), 448);
        assert_eq!(buffers.stream.len(), 448);
        assert_eq!(buffers.mic_out.len(), 448);
    }

    #[test]
    fn sidetone_changes_only_the_headphone_buffer() {
        let mut headphones = [0.25, 0.25];
        let mic_out = [0.5, 0.25];
        mix_sidetone(&mut headphones, &mic_out, 0.4);
        assert!((headphones[0] - 0.45).abs() < 1.0e-6);
        assert!((headphones[1] - 0.35).abs() < 1.0e-6);
        assert_eq!(mic_out, [0.5, 0.25]);
    }

    #[test]
    fn raw_sidetone_passes_quiet_speech_without_a_gate() {
        let mic = vec![0.01f32; 512];
        let mut out = vec![0.0f32; mic.len()];
        let mut filter = SidetoneFilter::default();
        filter.render(&mut out, &mic, 1.0, 1.0, false);
        let peak = out.iter().fold(0.0f32, |p, s| p.max(s.abs()));
        assert!((peak - 0.01).abs() < 1.0e-6, "quiet sidetone was gated: {peak}");
    }

    #[test]
    fn raw_sidetone_has_no_model_lookahead() {
        let mic = vec![0.25f32; 64];
        let mut out = vec![0.0f32; mic.len()];
        let mut filter = SidetoneFilter::default();
        filter.render(&mut out, &mic, 1.0, 1.0, false);
        assert!(out[0] > 0.2, "first sample was delayed: {}", out[0]);
    }

    #[test]
    fn raw_sidetone_highpass_keeps_a_low_tone_but_removes_dc() {
        let mic: Vec<f32> = (0..512)
            .map(|i| 0.3 + 0.1 * ((i as f32 * 0.1).sin()))
            .collect();
        let mut out = vec![0.0f32; mic.len()];
        let mut filter = SidetoneFilter::default();
        filter.render(&mut out, &mic, 1.0, 1.0, true);
        let tail = &out[256..];
        let mean = tail.iter().sum::<f32>() / tail.len() as f32;
        let ac = tail.iter().fold(0.0f32, |p, s| p.max((*s - mean).abs()));
        assert!(mean.abs() < 0.05, "DC remained in sidetone: {mean}");
        assert!(ac > 0.01, "highpass removed the tone: {ac}");
    }

    #[test]
    fn failed_channel_audio_falls_back_to_the_headphone_buffer() {
        let mut headphones = [0.1, 0.2];
        add_to_headphones(&mut headphones, &[0.3, 0.4]);
        assert!((headphones[0] - 0.4).abs() < 1.0e-6);
        assert!((headphones[1] - 0.6).abs() < 1.0e-6);
    }

}
