// Copyright (C) 2026 BoomBox contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! PipeWire backend, spoken through the Pulse compatibility API.
//!
//! PipeWire is the audio server on a current Linux desktop. It still offers
//! the older PulseAudio protocol, and that protocol is the straightforward way
//! to create a virtual speaker, move one application's audio onto it, and
//! record the result. A later version can sit inside the PipeWire graph as a
//! native filter; the mixer would not have to change.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use boombox_config::{match_key_for, Config, Pin, RouteTarget};
use boombox_engine::devices::{self, monitor};
use boombox_engine::{
    is_our_app, plan_moves, sink_for, BlockPeaks, DspParams, LiveApp, Mixer, BLOCK_FRAMES,
};
use libpulse_binding as pulse;
use libpulse_binding::callbacks::ListResult;
use libpulse_binding::context::introspect::Introspector;
use libpulse_binding::context::{Context, FlagSet, State};
use libpulse_binding::mainloop::standard::{IterateResult, Mainloop};
use libpulse_binding::sample::{Format, Spec};
use libpulse_binding::stream::Direction;
use libpulse_simple_binding::Simple;
use rtrb::{Consumer, Producer, RingBuffer};

use crate::model::{load_f32, store_f32, AudioDevice, Snapshot};

const SAMPLE_RATE: u32 = 48_000;

enum Command {
    Assign { index: u32, target: RouteTarget },
    Shutdown,
}

struct Shared {
    dsp: Mutex<DspParams>,
    pins: Mutex<Vec<Pin>>,
    route_unassigned: AtomicBool,
    apps: Mutex<Vec<LiveApp>>,
    outputs: Mutex<Vec<AudioDevice>>,
    inputs: Mutex<Vec<AudioDevice>>,
    output_device: Mutex<String>,
    input_device: Mutex<String>,
    restore_sink: Mutex<String>,
    output_epoch: AtomicU64,
    input_epoch: AtomicU64,
    channel_peak: [AtomicU32; 4],
    mic_peak: AtomicU32,
    headphone_peak: AtomicU32,
    status: Mutex<String>,
    target_status: Mutex<String>,
    target_profile: Mutex<Vec<f32>>,
    target_enroll: AtomicBool,
    target_enroll_cancel: AtomicBool,
    target_enrollment: Mutex<Option<Result<Vec<f32>, String>>>,
    enroll_active: AtomicBool,
    enroll_speech: AtomicU32,
    enroll_needed: AtomicU32,
    enroll_checking: AtomicBool,
    enroll_elapsed: AtomicU32,
    enroll_peak: AtomicU32,
    target_open: AtomicU32,
    target_source: AtomicU32,
    target_speaking: AtomicBool,
    warning: Mutex<Option<String>>,
}

pub struct Session {
    shared: Arc<Shared>,
    cmd_tx: Sender<Command>,
    running: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

impl Session {
    pub fn start(config: &Config) -> Result<Self, String> {
        let shared = Arc::new(Shared {
            dsp: Mutex::new(DspParams::from_config(config)),
            pins: Mutex::new(config.pins.clone()),
            route_unassigned: AtomicBool::new(config.route_unassigned_to_game),
            apps: Mutex::new(Vec::new()),
            outputs: Mutex::new(Vec::new()),
            inputs: Mutex::new(Vec::new()),
            output_device: Mutex::new(config.output_device.clone()),
            input_device: Mutex::new(config.input_device.clone()),
            restore_sink: Mutex::new(String::new()),
            output_epoch: AtomicU64::new(1),
            input_epoch: AtomicU64::new(1),
            channel_peak: std::array::from_fn(|_| AtomicU32::new(0)),
            mic_peak: AtomicU32::new(0),
            headphone_peak: AtomicU32::new(0),
            status: Mutex::new("Connecting…".into()),
            target_status: Mutex::new(String::new()),
            target_profile: Mutex::new(config.mic.voice_profile.clone()),
            target_enroll: AtomicBool::new(false),
            target_enroll_cancel: AtomicBool::new(false),
            target_enrollment: Mutex::new(None),
            enroll_active: AtomicBool::new(false),
            enroll_speech: AtomicU32::new(0),
            enroll_needed: AtomicU32::new(0),
            enroll_checking: AtomicBool::new(false),
            enroll_elapsed: AtomicU32::new(0),
            enroll_peak: AtomicU32::new(0),
            target_open: AtomicU32::new(1.0f32.to_bits()),
            target_source: AtomicU32::new(0),
            target_speaking: AtomicBool::new(false),
            warning: Mutex::new(None),
        });
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (boot_tx, boot_rx) = mpsc::channel();
        let running = Arc::new(AtomicBool::new(true));
        let control_shared = Arc::clone(&shared);
        let control_running = Arc::clone(&running);
        let control = thread::Builder::new()
            .name("boombox-control".into())
            .spawn(move || control_thread(control_shared, cmd_rx, control_running, boot_tx))
            .map_err(|err| err.to_string())?;

        let boot = boot_rx
            .recv_timeout(Duration::from_secs(8))
            .map_err(|_| "The audio server did not answer in time.".to_string())?;
        if let Err(err) = boot {
            running.store(false, Ordering::Relaxed);
            let _ = control.join();
            return Err(err);
        }

        let mut threads = vec![control];
        threads.extend(spawn_audio(Arc::clone(&shared), Arc::clone(&running))?);
        Ok(Self {
            shared,
            cmd_tx,
            running,
            threads,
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
            channel_peaks: std::array::from_fn(|i| {
                load_f32(self.shared.channel_peak[i].load(Ordering::Relaxed))
            }),
            channel_in_peaks: [0.0; 4],
            channel_post_peaks: [0.0; 4],
            mic_peak: load_f32(self.shared.mic_peak.load(Ordering::Relaxed)),
            mic_rms: 0.0,
            headphone_peak: load_f32(self.shared.headphone_peak.load(Ordering::Relaxed)),
            mic_in_peak: 0.0,
            mic_in_rms: 0.0,
            sidetone_rms: 0.0,
            aec_ref_peak: 0.0,
            aec_ref_rms: 0.0,
            aec_residual_peak: 0.0,
            aec_residual_rms: 0.0,
            aec_lag: 0,
            aec_frozen: false,
            mic_spectrum: [0.0; 10],
            sidetone_spectrum: [0.0; 10],
            sidetone_peak: 0.0,
            status: self
                .shared
                .status
                .lock()
                .map(|g| g.clone())
                .unwrap_or_default(),
            target_status: self
                .shared
                .target_status
                .lock()
                .map(|g| g.clone())
                .unwrap_or_default(),
            enroll_active: self.shared.enroll_active.load(Ordering::Relaxed),
            enroll_speech_ms: self.shared.enroll_speech.load(Ordering::Relaxed),
            enroll_needed_ms: self.shared.enroll_needed.load(Ordering::Relaxed),
            enroll_checking: self.shared.enroll_checking.load(Ordering::Relaxed),
            enroll_elapsed_ms: self.shared.enroll_elapsed.load(Ordering::Relaxed),
            enroll_peak: load_f32(self.shared.enroll_peak.load(Ordering::Relaxed)),
            target_open: load_f32(self.shared.target_open.load(Ordering::Relaxed)),
            target_source: self.shared.target_source.load(Ordering::Relaxed) as u8,
            target_speaking: self.shared.target_speaking.load(Ordering::Relaxed),
            warning: self.shared.warning.lock().ok().and_then(|g| g.clone()),
            saved_console: String::new(),
            saved_multimedia: String::new(),
            saved_comms_playback: String::new(),
            saved_comms_capture: String::new(),
            saved_capture: String::new(),
            virtual_status: String::new(),
        }
    }

    pub fn set_dsp(&self, params: DspParams) {
        if let Ok(mut slot) = self.shared.dsp.lock() {
            *slot = params;
        }
    }

    pub fn set_target_profile(&self, profile: &[f32]) {
        if let Ok(mut slot) = self.shared.target_profile.lock() {
            if *slot != profile {
                *slot = profile.to_vec();
            }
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
    }

    pub fn set_devices(&self, output: &str, input: &str) {
        let mut output_changed = false;
        let mut input_changed = false;
        if let Ok(mut slot) = self.shared.output_device.lock() {
            if *slot != output {
                *slot = output.to_string();
                output_changed = true;
            }
        }
        if let Ok(mut slot) = self.shared.input_device.lock() {
            if *slot != input {
                *slot = input.to_string();
                input_changed = true;
            }
        }
        if output_changed {
            self.shared.output_epoch.fetch_add(1, Ordering::Relaxed);
        }
        if input_changed {
            self.shared.input_epoch.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn assign(&self, index: u32, target: RouteTarget) {
        let _ = self.cmd_tx.send(Command::Assign { index, target });
    }

    /// Windows uses this for per-app endpoint overrides. Linux already has real channels.
    pub fn set_host_options(&self, _options: &crate::HostOptions) {}
}

impl Drop for Session {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Relaxed);
        let _ = self.cmd_tx.send(Command::Shutdown);
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

pub fn set_start_on_login(enabled: bool) -> Result<(), String> {
    let dir = autostart_dir();
    let path = dir.join("boombox.desktop");
    if !enabled {
        if path.exists() {
            std::fs::remove_file(&path).map_err(|err| err.to_string())?;
        }
        return Ok(());
    }
    std::fs::create_dir_all(&dir).map_err(|err| err.to_string())?;
    let exe = std::env::current_exe().map_err(|err| err.to_string())?;
    let text = format!(
        "[Desktop Entry]\nType=Application\nVersion=1.0\nName=Boom-Box\nComment=Local audio channels\nExec=\"{}\"\nTerminal=false\nCategories=AudioVideo;Audio;\nStartupNotify=false\nX-GNOME-Autostart-enabled=true\n",
        exe.display()
    );
    std::fs::write(path, text).map_err(|err| err.to_string())
}

fn autostart_dir() -> std::path::PathBuf {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            return std::path::PathBuf::from(xdg).join("autostart");
        }
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    std::path::PathBuf::from(home)
        .join(".config")
        .join("autostart")
}

fn control_thread(
    shared: Arc<Shared>,
    cmd_rx: Receiver<Command>,
    running: Arc<AtomicBool>,
    boot_tx: Sender<Result<(), String>>,
) {
    let mut mainloop = match Mainloop::new() {
        Some(mainloop) => mainloop,
        None => {
            let _ = boot_tx.send(Err("Could not create an audio main loop.".into()));
            return;
        }
    };
    let mut context = match Context::new(&mainloop, "Boom-Box") {
        Some(context) => context,
        None => {
            let _ = boot_tx.send(Err("Could not create an audio connection.".into()));
            return;
        }
    };
    if let Err(err) = context.connect(None, FlagSet::NOFLAGS, None) {
        let _ = boot_tx.send(Err(format!(
            "Could not connect to the audio server ({err}). Boom-Box uses PipeWire through its Pulse compatibility service."
        )));
        return;
    }
    if let Err(err) = wait_ready(&mut mainloop, &context) {
        let _ = boot_tx.send(Err(err));
        return;
    }

    let mut intro = context.introspect();
    let hardware = match prepare_devices(&mut mainloop, &mut intro, &shared) {
        Ok(hardware) => hardware,
        Err(err) => {
            let _ = boot_tx.send(Err(err));
            return;
        }
    };
    if shared.route_unassigned.load(Ordering::Relaxed) {
        let op = context.set_default_sink(devices::GAME, |_| {});
        drive(&mut mainloop, &op);
    }
    let _ = hardware;
    let _ = boot_tx.send(Ok(()));
    set_status(&shared, "Running");

    while running.load(Ordering::Relaxed) {
        match cmd_rx.recv_timeout(Duration::from_millis(250)) {
            Ok(Command::Shutdown) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Ok(Command::Assign { index, target }) => {
                let output = shared
                    .output_device
                    .lock()
                    .map(|g| g.clone())
                    .unwrap_or_default();
                if let Some(sink) = sink_for(target, &output) {
                    move_input(&mut mainloop, &mut intro, index, &sink);
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        if !running.load(Ordering::Relaxed) {
            break;
        }
        reconcile(&mut mainloop, &mut intro, &shared);
    }

    let restore = shared
        .restore_sink
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    if !restore.is_empty() {
        let op = context.set_default_sink(&restore, |_| {});
        drive(&mut mainloop, &op);
    }
    let _ = hardware;
    unload_ours(&mut mainloop, &mut intro);
    context.disconnect();
}

fn wait_ready(mainloop: &mut Mainloop, context: &Context) -> Result<(), String> {
    let start = Instant::now();
    loop {
        match context.get_state() {
            State::Ready => return Ok(()),
            State::Failed | State::Terminated => {
                return Err("The audio server refused the connection. Is PipeWire running, including its Pulse compatibility service?".into());
            }
            _ => {
                if start.elapsed() > Duration::from_secs(5) {
                    return Err("Timed out waiting for the audio server.".into());
                }
                let _ = mainloop.iterate(true);
            }
        }
    }
}

struct Prepared {
    module_ids: Vec<u32>,
}

fn prepare_devices(
    mainloop: &mut Mainloop,
    intro: &mut Introspector,
    shared: &Shared,
) -> Result<Prepared, String> {
    unload_ours(mainloop, intro);

    let mut module_ids = Vec::new();
    for (index, name) in devices::CHANNELS.iter().enumerate() {
        let args = null_sink_args(name, devices::DESCRIPTIONS[index]);
        module_ids.push(load_module(mainloop, intro, "module-null-sink", &args)?);
    }
    module_ids.push(load_module(
        mainloop,
        intro,
        "module-null-sink",
        &null_sink_args(devices::MIC_SINK, "Boom-Box Microphone"),
    )?);
    module_ids.push(load_module(
        mainloop,
        intro,
        "module-null-sink",
        &null_sink_args(devices::STREAM_SINK, "Boom-Box Stream"),
    )?);
    // Friendly recording names. If a remap fails, the ".monitor" source still works.
    let _ = load_optional(
        mainloop,
        intro,
        &mut module_ids,
        "module-remap-source",
        &remap_args(
            devices::MIC_SOURCE,
            &monitor(devices::MIC_SINK),
            "Boom-Box Microphone",
        ),
    );
    let _ = load_optional(
        mainloop,
        intro,
        &mut module_ids,
        "module-remap-source",
        &remap_args(
            devices::STREAM_SOURCE,
            &monitor(devices::STREAM_SINK),
            "Boom-Box Stream Mix",
        ),
    );
    for (index, name) in devices::CHANNELS.iter().enumerate() {
        let source = format!("boombox_{}_feed", ["game", "chat", "media", "aux"][index]);
        let description = format!("{} feed", devices::DESCRIPTIONS[index]);
        let _ = load_optional(
            mainloop,
            intro,
            &mut module_ids,
            "module-remap-source",
            &remap_args(&source, &monitor(name), &description),
        );
    }

    let sinks = list_sinks(mainloop, intro);
    let sources = list_sources(mainloop, intro);
    let server_default = server_default_sink(mainloop, intro);
    let hardware = sinks
        .iter()
        .find(|sink| !devices::is_ours(&sink.name))
        .map(|sink| sink.name.clone())
        .unwrap_or_default();
    let restore = if devices::is_ours(&server_default) {
        hardware.clone()
    } else {
        server_default.clone()
    };
    if let Ok(mut slot) = shared.restore_sink.lock() {
        *slot = restore.clone();
    }
    let configured = shared
        .output_device
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    let output = if !configured.is_empty() && sinks.iter().any(|sink| sink.name == configured) {
        configured
    } else if !restore.is_empty() && !devices::is_ours(&restore) {
        restore.clone()
    } else if !hardware.is_empty() {
        hardware
    } else {
        if let Ok(mut warning) = shared.warning.lock() {
            *warning = Some(
                "No hardware output was found. The mix is staying inside Boom-Box until you pick one."
                    .into(),
            );
        }
        String::new()
    };
    if let Ok(mut slot) = shared.output_device.lock() {
        *slot = output;
    }
    publish_devices(shared, &sinks, &sources);
    Ok(Prepared { module_ids })
}

fn null_sink_args(name: &str, description: &str) -> String {
    // The module argument is split on spaces, and quotes are not kept, so a
    // description cannot contain a space. Hyphens stay readable in device lists.
    let description = description.replace(' ', "-");
    format!(
        "sink_name={name} rate=48000 channels=2 channel_map=front-left,front-right sink_properties=device.description={description}"
    )
}

fn remap_args(source_name: &str, master: &str, description: &str) -> String {
    let description = description.replace(' ', "-");
    format!(
        "source_name={source_name} master={master} source_properties=device.description={description}"
    )
}

fn load_module(
    mainloop: &mut Mainloop,
    intro: &mut Introspector,
    name: &str,
    args: &str,
) -> Result<u32, String> {
    let index = Rc::new(Cell::new(None));
    let op = {
        let index = Rc::clone(&index);
        intro.load_module(name, args, move |idx| index.set(Some(idx)))
    };
    drive(mainloop, &op);
    match index.get() {
        Some(idx) if idx != pulse::def::INVALID_INDEX => Ok(idx),
        _ => Err(format!("Could not create audio device ({name} {args}).")),
    }
}

fn load_optional(
    mainloop: &mut Mainloop,
    intro: &mut Introspector,
    ids: &mut Vec<u32>,
    name: &str,
    args: &str,
) -> Result<(), String> {
    match load_module(mainloop, intro, name, args) {
        Ok(id) => {
            ids.push(id);
            Ok(())
        }
        Err(err) => {
            log::warn!("{err}");
            Err(err)
        }
    }
}

fn unload_ours(mainloop: &mut Mainloop, intro: &mut Introspector) {
    let modules = list_modules(mainloop, intro);
    for module in modules {
        let arg = module.argument;
        if arg.contains("sink_name=boombox_") || arg.contains("source_name=boombox_") {
            let op = intro.unload_module(module.index, |_| {});
            drive(mainloop, &op);
        }
    }
}

fn reconcile(mainloop: &mut Mainloop, intro: &mut Introspector, shared: &Shared) {
    let sinks = list_sinks(mainloop, intro);
    let sources = list_sources(mainloop, intro);
    publish_devices(shared, &sinks, &sources);
    let apps = list_apps(mainloop, intro, &sinks);
    let pins = shared.pins.lock().map(|g| g.clone()).unwrap_or_default();
    let output = shared
        .output_device
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    let route = shared.route_unassigned.load(Ordering::Relaxed);
    let moves = plan_moves(&pins, &apps, &output, route, std::process::id());
    for request in moves {
        move_input(mainloop, intro, request.index, &request.sink_name);
    }
    let visible: Vec<LiveApp> = apps
        .into_iter()
        .filter(|app| !is_our_app(app.pid, std::process::id(), &app.label, &app.binary))
        .collect();
    if let Ok(mut slot) = shared.apps.lock() {
        *slot = visible;
    }
}

fn publish_devices(shared: &Shared, sinks: &[SinkRow], sources: &[SourceRow]) {
    let outputs: Vec<AudioDevice> = sinks
        .iter()
        .filter(|sink| !devices::is_ours(&sink.name))
        .map(|sink| AudioDevice {
            name: sink.name.clone(),
            description: if sink.description.is_empty() {
                sink.name.clone()
            } else {
                sink.description.clone()
            },
        })
        .collect();
    let inputs: Vec<AudioDevice> = sources
        .iter()
        .filter(|source| !devices::is_ours(&source.name) && !source.name.contains("boombox_"))
        .map(|source| AudioDevice {
            name: source.name.clone(),
            description: if source.description.is_empty() {
                source.name.clone()
            } else {
                source.description.clone()
            },
        })
        .collect();
    if let Ok(mut slot) = shared.outputs.lock() {
        *slot = outputs;
    }
    if let Ok(mut slot) = shared.inputs.lock() {
        *slot = inputs;
    }
}

struct SinkRow {
    index: u32,
    name: String,
    description: String,
}

struct SourceRow {
    name: String,
    description: String,
}

struct ModuleRow {
    index: u32,
    argument: String,
}

fn list_sinks(mainloop: &mut Mainloop, intro: &mut Introspector) -> Vec<SinkRow> {
    let rows = Rc::new(std::cell::RefCell::new(Vec::new()));
    let op = {
        let rows = Rc::clone(&rows);
        intro.get_sink_info_list(move |item| {
            if let ListResult::Item(info) = item {
                rows.borrow_mut().push(SinkRow {
                    index: info.index,
                    name: info.name.as_deref().unwrap_or("").to_string(),
                    description: info.description.as_deref().unwrap_or("").to_string(),
                });
            }
        })
    };
    drive(mainloop, &op);
    rows.take()
}

fn list_sources(mainloop: &mut Mainloop, intro: &mut Introspector) -> Vec<SourceRow> {
    let rows = Rc::new(std::cell::RefCell::new(Vec::new()));
    let op = {
        let rows = Rc::clone(&rows);
        intro.get_source_info_list(move |item| {
            if let ListResult::Item(info) = item {
                rows.borrow_mut().push(SourceRow {
                    name: info.name.as_deref().unwrap_or("").to_string(),
                    description: info.description.as_deref().unwrap_or("").to_string(),
                });
            }
        })
    };
    drive(mainloop, &op);
    rows.take()
}

fn list_modules(mainloop: &mut Mainloop, intro: &mut Introspector) -> Vec<ModuleRow> {
    let rows = Rc::new(std::cell::RefCell::new(Vec::new()));
    let op = {
        let rows = Rc::clone(&rows);
        intro.get_module_info_list(move |item| {
            if let ListResult::Item(info) = item {
                rows.borrow_mut().push(ModuleRow {
                    index: info.index,
                    argument: info.argument.as_deref().unwrap_or("").to_string(),
                });
            }
        })
    };
    drive(mainloop, &op);
    rows.take()
}

fn server_default_sink(mainloop: &mut Mainloop, intro: &mut Introspector) -> String {
    let name = Rc::new(std::cell::RefCell::new(String::new()));
    let op = {
        let name = Rc::clone(&name);
        intro.get_server_info(move |info| {
            if let Some(sink) = info.default_sink_name.as_deref() {
                *name.borrow_mut() = sink.to_string();
            }
        })
    };
    drive(mainloop, &op);
    name.take()
}

struct RawApp {
    index: u32,
    label: String,
    binary: String,
    pid: Option<u32>,
    sink_index: u32,
    target: String,
}

fn list_apps(mainloop: &mut Mainloop, intro: &mut Introspector, sinks: &[SinkRow]) -> Vec<LiveApp> {
    let rows = Rc::new(std::cell::RefCell::new(Vec::new()));
    let op = {
        let rows = Rc::clone(&rows);
        intro.get_sink_input_info_list(move |item| {
            if let ListResult::Item(info) = item {
                let label = info
                    .proplist
                    .get_str("application.name")
                    .or_else(|| info.name.as_deref().map(|text| text.to_string()))
                    .unwrap_or_else(|| "Unknown".into());
                let binary = info
                    .proplist
                    .get_str("application.process.binary")
                    .unwrap_or_default();
                let pid = info
                    .proplist
                    .get_str("application.process.id")
                    .and_then(|text| text.parse().ok());
                rows.borrow_mut().push(RawApp {
                    index: info.index,
                    label,
                    binary,
                    pid,
                    sink_index: info.sink,
                    target: info.proplist.get_str("target.object").unwrap_or_default(),
                });
            }
        })
    };
    drive(mainloop, &op);
    rows.take()
        .into_iter()
        .map(|app| {
            let by_index = sinks
                .iter()
                .find(|sink| sink.index == app.sink_index)
                .map(|sink| sink.name.clone());
            let sink_name = by_index.unwrap_or(app.target);
            LiveApp {
                index: app.index,
                match_key: match_key_for(&app.binary, &app.label),
                label: app.label,
                binary: app.binary,
                sink_name,
                pid: app.pid,
                capture_peak: 0.0,
                capture_input: String::new(),
            }
        })
        .collect()
}

fn move_input(mainloop: &mut Mainloop, intro: &mut Introspector, index: u32, sink: &str) {
    let op = intro.move_sink_input_by_name(index, sink, None);
    drive(mainloop, &op);
}

fn drive<C: ?Sized>(mainloop: &mut Mainloop, op: &pulse::operation::Operation<C>) {
    let start = Instant::now();
    while op.get_state() == pulse::operation::State::Running {
        if start.elapsed() > Duration::from_secs(3) {
            break;
        }
        match mainloop.iterate(true) {
            IterateResult::Quit(_) | IterateResult::Err(_) => break,
            IterateResult::Success(_) => {}
        }
    }
}

fn set_status(shared: &Shared, text: &str) {
    if let Ok(mut slot) = shared.status.lock() {
        *slot = text.to_string();
    }
}

fn spawn_audio(
    shared: Arc<Shared>,
    running: Arc<AtomicBool>,
) -> Result<Vec<JoinHandle<()>>, String> {
    let mut threads = Vec::new();
    let mut consumers = Vec::new();
    for (index, name) in devices::CHANNELS.iter().enumerate() {
        let (producer, consumer) = RingBuffer::<f32>::new(16_384);
        consumers.push(consumer);
        let running = Arc::clone(&running);
        let device = monitor(name);
        let label = format!("Boom-Box {}", devices::DESCRIPTIONS[index]);
        threads.push(spawn_capture(device, label, producer, running)?);
    }
    let (mic_producer, mic_consumer) = RingBuffer::<f32>::new(16_384);
    threads.push(spawn_mic_capture(
        Arc::clone(&shared),
        Arc::clone(&running),
        mic_producer,
    )?);
    let shared_mix = Arc::clone(&shared);
    let running_mix = Arc::clone(&running);
    threads.push(
        thread::Builder::new()
            .name("boombox-mix".into())
            .spawn(move || mix_thread(shared_mix, running_mix, consumers, mic_consumer))
            .map_err(|err| err.to_string())?,
    );
    Ok(threads)
}

fn spawn_capture(
    device: String,
    label: String,
    producer: Producer<f32>,
    running: Arc<AtomicBool>,
) -> Result<JoinHandle<()>, String> {
    thread::Builder::new()
        .name(label.clone())
        .spawn(move || capture_loop(device, label, producer, running, None))
        .map_err(|err| err.to_string())
}

fn spawn_mic_capture(
    shared: Arc<Shared>,
    running: Arc<AtomicBool>,
    producer: Producer<f32>,
) -> Result<JoinHandle<()>, String> {
    thread::Builder::new()
        .name("boombox-mic".into())
        .spawn(move || mic_capture_loop(shared, running, producer))
        .map_err(|err| err.to_string())
}

fn mic_capture_loop(shared: Arc<Shared>, running: Arc<AtomicBool>, mut producer: Producer<f32>) {
    let spec = spec();
    let bytes = BLOCK_FRAMES * 2 * 4;
    let attr = pulse::def::BufferAttr {
        maxlength: u32::MAX,
        tlength: u32::MAX,
        prebuf: 0,
        minreq: u32::MAX,
        fragsize: bytes as u32,
    };
    let mut buf = vec![0u8; bytes];
    let mut epoch_seen = u64::MAX;
    let mut simple: Option<Simple> = None;
    let mut logged_failure = false;
    while running.load(Ordering::Relaxed) {
        let epoch = shared.input_epoch.load(Ordering::Relaxed);
        if simple.is_none() || epoch != epoch_seen {
            epoch_seen = epoch;
            let device = shared
                .input_device
                .lock()
                .map(|g| g.clone())
                .unwrap_or_default();
            let target = if device.is_empty() {
                None
            } else {
                Some(device)
            };
            simple = match Simple::new(
                None,
                "Boom-Box",
                Direction::Record,
                target.as_deref(),
                "Boom-Box microphone in",
                &spec,
                None,
                Some(&attr),
            ) {
                Ok(simple) => Some(simple),
                Err(err) => {
                    if !logged_failure {
                        log::error!("could not open the microphone: {err}");
                        logged_failure = true;
                    }
                    thread::sleep(Duration::from_secs(2));
                    None
                }
            };
        }
        let Some(open) = simple.as_ref() else {
            continue;
        };
        if open.read(&mut buf).is_err() {
            simple = None;
            continue;
        }
        if producer.slots() < BLOCK_FRAMES * 2 {
            continue;
        }
        for chunk in buf.chunks_exact(4) {
            let sample = f32::from_ne_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            if producer.push(sample).is_err() {
                break;
            }
        }
    }
}

fn capture_loop(
    device: String,
    label: String,
    mut producer: Producer<f32>,
    running: Arc<AtomicBool>,
    source_override: Option<String>,
) {
    let target = source_override.unwrap_or(device);
    let spec = spec();
    let bytes = BLOCK_FRAMES * 2 * 4;
    let attr = pulse::def::BufferAttr {
        maxlength: u32::MAX,
        tlength: u32::MAX,
        prebuf: 0,
        minreq: u32::MAX,
        fragsize: bytes as u32,
    };
    let simple = match Simple::new(
        None,
        "Boom-Box",
        Direction::Record,
        Some(&target),
        &label,
        &spec,
        None,
        Some(&attr),
    ) {
        Ok(simple) => simple,
        Err(err) => {
            log::error!("could not record {target}: {err}");
            return;
        }
    };
    let mut buf = vec![0u8; bytes];
    while running.load(Ordering::Relaxed) {
        if simple.read(&mut buf).is_err() {
            break;
        }
        if producer.slots() < BLOCK_FRAMES * 2 {
            continue;
        }
        for chunk in buf.chunks_exact(4) {
            let sample = f32::from_ne_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            if producer.push(sample).is_err() {
                break;
            }
        }
    }
}

fn mix_thread(
    shared: Arc<Shared>,
    running: Arc<AtomicBool>,
    mut consumers: Vec<Consumer<f32>>,
    mut mic_consumer: Consumer<f32>,
) {
    let spec = spec();
    let block_samples = BLOCK_FRAMES * 2;
    let bytes = block_samples * 4;
    let attr = pulse::def::BufferAttr {
        maxlength: u32::MAX,
        tlength: (bytes * 4) as u32,
        prebuf: 0,
        minreq: u32::MAX,
        fragsize: u32::MAX,
    };
    thread::sleep(Duration::from_millis(80));
    let mut output_epoch = 0u64;
    let mut play: Option<Simple> = None;
    let stream = open_playback(devices::STREAM_SINK, "Boom-Box stream", &spec, &attr);
    let mic_out = open_playback(devices::MIC_SINK, "Boom-Box microphone", &spec, &attr);
    let mut mixer = Mixer::new();
    let mut target_profile = shared
        .target_profile
        .lock()
        .map(|profile| profile.clone())
        .unwrap_or_default();
    mixer.set_target_profile(&target_profile);
    let mut inputs = [(); 4].map(|_| vec![0.0f32; block_samples]);
    let mut mic = vec![0.0f32; block_samples];
    let mut headphones = vec![0.0f32; block_samples];
    let mut stream_buf = vec![0.0f32; block_samples];
    let mut mic_buf = vec![0.0f32; block_samples];
    let mut bytes_buf = vec![0u8; bytes];
    let mut held = [0.0f32; 4];
    let mut held_mic = 0.0f32;
    let mut held_hp = 0.0f32;

    while running.load(Ordering::Relaxed) {
        let latest_profile = shared
            .target_profile
            .lock()
            .map(|profile| profile.clone())
            .unwrap_or_default();
        if latest_profile != target_profile {
            target_profile = latest_profile;
            mixer.set_target_profile(&target_profile);
        }
        if shared.target_enroll_cancel.swap(false, Ordering::Relaxed) {
            mixer.cancel_target_enrollment();
        }
        if shared.target_enroll.swap(false, Ordering::Relaxed) {
            mixer.start_target_enrollment();
        }
        let epoch = shared.output_epoch.load(Ordering::Relaxed);
        if play.is_none() || epoch != output_epoch {
            output_epoch = epoch;
            let device = shared
                .output_device
                .lock()
                .map(|g| g.clone())
                .unwrap_or_default();
            play = if device.is_empty() || devices::is_ours(&device) {
                None
            } else {
                open_playback(&device, "Boom-Box headphones", &spec, &attr)
            };
        }
        for (consumer, input) in consumers.iter_mut().zip(inputs.iter_mut()) {
            pop_block(consumer, input);
        }
        pop_block(&mut mic_consumer, &mut mic);
        let params = shared
            .dsp
            .lock()
            .map(|g| *g)
            .unwrap_or_else(|_| DspParams::from_config(&Config::default()));
        let peaks: BlockPeaks = mixer.process(
            &params,
            [&inputs[0], &inputs[1], &inputs[2], &inputs[3]],
            &mic,
            &mut headphones,
            &mut stream_buf,
            &mut mic_buf,
        );
        if let Some(result) = mixer.take_target_enrollment() {
            if let Ok(mut slot) = shared.target_enrollment.lock() {
                *slot = Some(result);
            }
        }
        let info = mixer.target_enrollment_info();
        shared.enroll_active.store(info.active, Ordering::Relaxed);
        shared.enroll_speech.store(info.speech_ms, Ordering::Relaxed);
        shared.enroll_needed.store(info.needed_ms, Ordering::Relaxed);
        shared.enroll_checking.store(info.checking, Ordering::Relaxed);
        shared.enroll_elapsed.store(info.elapsed_ms, Ordering::Relaxed);
        shared.enroll_peak.store(store_f32(info.peak), Ordering::Relaxed);
        let live = mixer.target_match();
        shared.target_open.store(store_f32(live.openness), Ordering::Relaxed);
        shared.target_source.store(u32::from(live.source.to_u8()), Ordering::Relaxed);
        shared.target_speaking.store(live.speaking, Ordering::Relaxed);
        let target_status = mixer.target_status().to_string();
        if let Ok(mut slot) = shared.target_status.lock() {
            if *slot != target_status {
                *slot = target_status;
            }
        }
        for i in 0..4 {
            held[i] = peaks.channels[i].max(held[i] * 0.86);
            shared.channel_peak[i].store(store_f32(held[i]), Ordering::Relaxed);
        }
        held_mic = peaks.mic.max(held_mic * 0.86);
        held_hp = peaks.headphones.max(held_hp * 0.86);
        shared
            .mic_peak
            .store(store_f32(held_mic), Ordering::Relaxed);
        shared
            .headphone_peak
            .store(store_f32(held_hp), Ordering::Relaxed);
        if let Some(play) = &play {
            let _ = write_samples(play, &headphones, &mut bytes_buf);
        } else {
            thread::sleep(Duration::from_millis(5));
        }
        if params.stream_mix {
            if let Some(stream) = &stream {
                let _ = write_samples(stream, &stream_buf, &mut bytes_buf);
            }
        }
        if let Some(mic_out) = &mic_out {
            let _ = write_samples(mic_out, &mic_buf, &mut bytes_buf);
        }
    }
}

fn open_playback(
    device: &str,
    label: &str,
    spec: &Spec,
    attr: &pulse::def::BufferAttr,
) -> Option<Simple> {
    match Simple::new(
        None,
        "Boom-Box",
        Direction::Playback,
        Some(device),
        label,
        spec,
        None,
        Some(attr),
    ) {
        Ok(simple) => Some(simple),
        Err(err) => {
            log::error!("could not play to {device}: {err}");
            None
        }
    }
}

fn spec() -> Spec {
    Spec {
        format: Format::F32le,
        channels: 2,
        rate: SAMPLE_RATE,
    }
}

fn pop_block(consumer: &mut Consumer<f32>, dst: &mut [f32]) {
    let mut filled = 0;
    while filled < dst.len() {
        match consumer.pop() {
            Ok(sample) => {
                dst[filled] = sample;
                filled += 1;
            }
            Err(_) => break,
        }
    }
    dst[filled..].fill(0.0);
}

fn write_samples(
    simple: &Simple,
    samples: &[f32],
    bytes: &mut [u8],
) -> Result<(), pulse::error::PAErr> {
    for (chunk, sample) in bytes.chunks_exact_mut(4).zip(samples) {
        chunk.copy_from_slice(&sample.to_ne_bytes());
    }
    simple.write(&bytes[..samples.len() * 4])
}
