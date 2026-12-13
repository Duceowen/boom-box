// Copyright (C) 2026 BoomBox contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! My Voice: keeps your voice and turns other people down.
//!
//! Your audio is never held back. Every sample goes out as soon as the noise
//! model has cleaned it, times a gain. Three checks set that gain:
//!
//! 1. Voice Lock (`voxlock.rs`): a speaker-extraction model on a 16 kHz copy
//!    says every 10 ms how much of the sound is you. It is the main decision.
//! 2. A level check from enrollment. A close headset mic hears you much
//!    louder than someone across the room, so a burst that starts far quieter
//!    than you, and no bassier, is turned down at once, before the model has
//!    heard enough of it.
//! 3. The voiceprint check below compares the last half second with your
//!    voiceprint ten times a second. It decides when Voice Lock is missing,
//!    still loading or behind, and for profiles from before Voice Lock.
//!
//! The gain is one number for the whole sound, so the voice keeps its full
//! 48 kHz band. It also means someone talking at the same time as you can be
//! turned down, but not removed.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ort::session::{builder::GraphOptimizationLevel, Session};
use ort::value::Tensor;
use realfft::RealFftPlanner;
use rtrb::{Consumer, Producer, RingBuffer};

use crate::voxlock::{Decimator, LockState, VoiceLock, REFERENCE_SAMPLES};
use crate::{
    db_to_lin, lin_to_db, smooth_coeff, Biquad, FilterKind, VoiceMode, VoiceParams, SAMPLE_RATE,
};

const MODEL_BYTES: u64 = 26_530_309;
const EMBEDDING_DIM: usize = 256;
/// Each check looks at the last half second of 16 kHz audio, the same length
/// as one enrollment window, so live scores compare like with like.
const WINDOW: usize = 8_000;
/// A check every 100 ms (16 kHz samples).
const HOP: usize = 1_600;
const ENROLL_WINDOW: usize = 8_000;
const ENROLL_TIMEOUT: Duration = Duration::from_secs(45);
/// Enrollment listens until it has heard this much speech (12 s at 16 kHz).
const ENROLL_SPEECH: usize = 12 * 16_000;
/// At the timeout, this much speech is still enough (8 s).
const ENROLL_MIN_SPEECH: usize = 8 * 16_000;
/// Longest enrollment recording kept (16 kHz samples).
const ENROLL_MAX: usize = 50 * 16_000;
/// 10 ms frames quieter than this (dBFS) are not counted as speech.
const ENROLL_SPEECH_DB: f32 = -52.0;
/// Usable half-second windows needed for a voiceprint.
const ENROLL_MIN_WINDOWS: usize = 6;
const MIN_CONSISTENCY: f32 = 0.20;
/// Live audio queued for the worker (2 s at 16 kHz). If the worker falls
/// behind, new samples are dropped rather than the audio thread waiting.
const LIVE_RING: usize = 32_000;
// The voiceprint decision rule below was tuned by replaying recorded scores:
// the owner's headset recordings against their own voiceprint, and three
// synthetic Windows voices standing in for someone else. With these values
// the owner was never muted, the other voices were muted at least 90% of the
// time they spoke, and the owner was heard again within 0.5 s of answering
// someone else.
/// Scores averaged for each decision. Half-second windows score noisily, and
/// a single low one should not mute you.
const SMOOTH: usize = 5;
/// Low averages in a row before the microphone fades down.
const CLOSE_AFTER: u32 = 2;
/// Too-little-speech checks in a row that count as a real pause and open the
/// microphone again (0.8 s of checks, each looking back half a second).
const PAUSE_AFTER: u32 = 8;
/// A saved profile: the voiceprint, then [PROFILE_MARK, your level in dB,
/// your tilt in dB, 0], then three seconds of your voice for Voice Lock.
pub const PROFILE_LEN: usize = EMBEDDING_DIM + 4 + REFERENCE_SAMPLES;
const PROFILE_MARK: f32 = 2.0;
/// 48 kHz samples per analysis frame (10 ms).
const FRAME_48K: usize = 480;
/// A Voice Lock decision older than this (16 kHz samples: 300 ms) is stale.
const STALE: u64 = 4_800;
/// Quiet frames after which the next sound starts a new burst (250 ms).
const NEW_BURST_AFTER: u32 = 25;
/// Pre-gate: a burst whose first 30 ms stay this far under your speaking
/// level...
const FAR_DB: f32 = 18.0;
/// ...and is no bassier than you, give or take this, is someone farther away.
const FAR_TILT_MARGIN: f32 = 3.0;
/// A far burst opens once it is within this of your level and Voice Lock
/// agrees it is you.
const NEAR_DB: f32 = 10.0;
/// After Voice Lock hears someone else, frames to stay down (150 ms)...
const HOLD_FRAMES: u32 = 15;
/// ...unless this many frames in a row are clearly you (30 ms).
const RELEASE_FRAMES: u32 = 3;
/// Load ONNX Runtime once for the process.
pub(crate) fn init_ort(runtime: &Path) -> Result<(), String> {
    static INIT: OnceLock<Result<(), String>> = OnceLock::new();
    INIT.get_or_init(|| {
        if !runtime.is_file() {
            return Err("ONNX Runtime is unavailable".into());
        }
        ort::init_from(runtime)
            .map_err(|err| format!("could not load ONNX Runtime: {err}"))?
            .commit();
        Ok(())
    })
    .clone()
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct EnrollmentInfo {
    pub active: bool,
    /// Speech heard so far, and how much is needed.
    pub speech_ms: u32,
    pub needed_ms: u32,
    /// Enough was heard; the profile is being built.
    pub checking: bool,
    pub elapsed_ms: u32,
    pub peak: f32,
}

enum Command {
    /// The voiceprint to compare against, or none.
    Profile(Option<Vec<f32>>),
    /// Start reading live 16 kHz microphone audio from this queue.
    Live(Consumer<f32>),
    StopLive,
    /// The whole enrollment recording (16 kHz).
    EnrollAll { audio: Vec<f32> },
}

#[derive(Debug)]
enum Response {
    /// Cosine match with the voiceprint, or -2 when there was too little
    /// speech in the window to judge.
    Score(Result<f32, String>),
    /// Voiceprints of the usable half-second windows, and the best three
    /// seconds for Voice Lock.
    Enrollment(Result<(Vec<Vec<f32>>, Vec<f32>), String>),
}
struct SpeakerModel {
    session: Session,
}

impl SpeakerModel {
    fn load(model: &Path, runtime: &Path) -> Result<Self, String> {
        let size = std::fs::metadata(model)
            .map_err(|err| format!("speaker model is unavailable: {err}"))?
            .len();
        if size != MODEL_BYTES {
            return Err(format!("speaker model has the wrong size ({size} bytes)"));
        }
        if !runtime.is_file() {
            return Err("ONNX Runtime is unavailable".into());
        }
        if std::env::var_os("OMP_NUM_THREADS").is_none() {
            unsafe {
                std::env::set_var("OMP_NUM_THREADS", "1");
            }
        }
        init_ort(runtime)?;
        let session = Session::builder()
            .and_then(|builder| {
                builder
                    .with_intra_threads(1)?
                    .with_optimization_level(GraphOptimizationLevel::Level1)?
                    .commit_from_file(model)
            })
            .map_err(|err| format!("could not load the speaker model: {err}"))?;
        Ok(Self { session })
    }

    fn embed(&mut self, window: &[f32]) -> Result<Option<Vec<f32>>, String> {
        let mut voiced = Vec::with_capacity(window.len());
        for frame in window.chunks_exact(400) {
            let rms = (frame.iter().map(|sample| sample * sample).sum::<f32>()
                / frame.len() as f32)
                .sqrt();
            if rms >= 0.0008 {
                voiced.extend_from_slice(frame);
            }
        }
        if voiced.len() < 2_400 {
            return Ok(None);
        }
        let features = fbank(&voiced);
        if features.is_empty() {
            return Ok(None);
        }
        let flat: Vec<f32> = features.iter().flatten().copied().collect();
        let shape = [1, features.len() as i64, N_MELS as i64];
        let input = Tensor::from_array((shape, flat))
            .map_err(|err| format!("speaker input failed: {err}"))?;
        let mut outputs = self
            .session
            .run(ort::inputs!["feats" => input])
            .map_err(|err| format!("speaker inference failed: {err}"))?;
        let value = outputs
            .remove("embs")
            .ok_or_else(|| "speaker model returned no embedding".to_string())?;
        let (_shape, values) = value
            .try_extract_tensor::<f32>()
            .map_err(|err| format!("speaker output failed: {err}"))?;
        if values.len() != EMBEDDING_DIM {
            return Err(format!("speaker model returned {} values", values.len()));
        }
        Ok(normalize(values.to_vec()))
    }
}

/// Loads the model on first use. A missing file can appear later (an install
/// finishing), so a failure is retried every couple of seconds.
struct ModelSlot {
    path: PathBuf,
    runtime: PathBuf,
    speaker: Option<SpeakerModel>,
    failure: Option<String>,
    failed_at: Option<Instant>,
}

impl ModelSlot {
    fn get(&mut self) -> Result<&mut SpeakerModel, String> {
        let retry = self
            .failed_at
            .map(|at| at.elapsed() >= Duration::from_secs(2))
            .unwrap_or(true);
        if self.speaker.is_none() && (self.failure.is_none() || retry) {
            match SpeakerModel::load(&self.path, &self.runtime) {
                Ok(loaded) => {
                    self.speaker = Some(loaded);
                    self.failure = None;
                    self.failed_at = None;
                }
                Err(err) => {
                    self.failure = Some(err);
                    self.failed_at = Some(Instant::now());
                }
            }
        }
        match (self.speaker.as_mut(), self.failure.as_ref()) {
            (Some(speaker), _) => Ok(speaker),
            (None, Some(err)) => Err(err.clone()),
            (None, None) => Err("speaker model is not loaded".into()),
        }
    }
}

fn worker(
    model: PathBuf,
    runtime: PathBuf,
    commands: Receiver<Command>,
    responses: Sender<Response>,
    stop: Arc<AtomicBool>,
) {
    let mut slot = ModelSlot {
        path: model,
        runtime,
        speaker: None,
        failure: None,
        failed_at: None,
    };
    let mut profile: Option<Vec<f32>> = None;
    let mut live: Option<Consumer<f32>> = None;
    let mut window: VecDeque<f32> = VecDeque::with_capacity(WINDOW);
    let mut fresh = 0usize;
    let mut contiguous: Vec<f32> = Vec::with_capacity(WINDOW);
    let mut busy = Duration::ZERO;
    let mut heard = 0usize;
    let mut report_at = Instant::now() + Duration::from_secs(20);
    while !stop.load(Ordering::Relaxed) {
        // Wake at least every 20 ms so live audio keeps moving.
        match commands.recv_timeout(Duration::from_millis(20)) {
            Ok(Command::Profile(next)) => profile = next,
            Ok(Command::Live(consumer)) => {
                live = Some(consumer);
                window.clear();
                fresh = 0;
            }
            Ok(Command::StopLive) => {
                live = None;
                window.clear();
                fresh = 0;
            }
            Ok(Command::EnrollAll { audio }) => {
                let result = slot.get().and_then(|speaker| {
                    let mut embeddings = Vec::new();
                    for window in audio.chunks_exact(ENROLL_WINDOW) {
                        if let Some(embedding) = speaker.embed(window)? {
                            embeddings.push(embedding);
                        }
                    }
                    Ok((embeddings, best_reference(&audio)))
                });
                let _ = responses.send(Response::Enrollment(result));
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        let Some(consumer) = live.as_mut() else {
            continue;
        };
        while let Ok(sample) = consumer.pop() {
            if window.len() == WINDOW {
                window.pop_front();
            }
            window.push_back(sample);
            fresh += 1;
            heard += 1;
        }
        if Instant::now() >= report_at && heard > 0 {
            let seconds = heard as f32 / 16_000.0;
            log::info!(
                "Voiceprint check: {:.0}% of one core over the last {:.0} s",
                100.0 * busy.as_secs_f32() / seconds,
                seconds
            );
            busy = Duration::ZERO;
            heard = 0;
            report_at = Instant::now() + Duration::from_secs(600);
        }
        if fresh < HOP || window.len() < WINDOW {
            continue;
        }
        // One check per wake. If a check ran long, the next one simply uses
        // the newest half second.
        fresh = 0;
        let Some(voiceprint) = profile.as_ref() else {
            continue;
        };
        contiguous.clear();
        contiguous.extend(window.iter().copied());
        let started = Instant::now();
        let result = slot.get().and_then(|speaker| {
            speaker.embed(&contiguous).map(|embedding| {
                embedding
                    .as_ref()
                    .map(|value| cosine(voiceprint, value))
                    .unwrap_or(-2.0)
            })
        });
        busy += started.elapsed();
        let _ = responses.send(Response::Score(result));
    }
}

/// Where the My voice decision is coming from right now.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MatchSource {
    /// My voice is off or not enrolled.
    #[default]
    Off,
    /// The Voice Lock model is loading.
    Starting,
    /// The Voice Lock model decides.
    VoiceLock,
    /// The voiceprint check decides: an older profile, or Voice Lock is
    /// missing or behind.
    Voiceprint,
}

impl MatchSource {
    pub fn to_u8(self) -> u8 {
        match self {
            Self::Off => 0,
            Self::Starting => 1,
            Self::VoiceLock => 2,
            Self::Voiceprint => 3,
        }
    }

    pub fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::Starting,
            2 => Self::VoiceLock,
            3 => Self::Voiceprint,
            _ => Self::Off,
        }
    }
}

/// What the live "match" indicator shows.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct MatchInfo {
    pub source: MatchSource,
    /// How far open the microphone is: 1 passes, 0 is fully turned down.
    pub openness: f32,
    /// Someone is talking into the microphone right now.
    pub speaking: bool,
}

/// The start of a stretch of sound after a pause.
#[derive(Clone, Copy, Debug)]
struct Burst {
    /// Voice Lock input position (16 kHz samples) where it started.
    start: u64,
    frames: u32,
    peak_db: f32,
    tilt_sum: f32,
    /// Judged to be someone across the room from its first 30 ms.
    far: bool,
    /// Frames to stay down after Voice Lock heard someone else, and strong
    /// "you" frames in a row that end that early.
    hold: u32,
    strong: u32,
}

pub struct TargetVoiceGate {
    enabled: bool,
    threshold: f32,
    strength: f32,
    floor_db: f32,
    /// Unit-length voiceprint.
    profile: Option<Vec<f32>>,
    /// Three seconds of your voice for Voice Lock (16 kHz).
    reference: Option<Vec<f32>>,
    /// Your speaking level and spectral tilt from enrollment (dB).
    enrolled_level: Option<f32>,
    enrolled_tilt: Option<f32>,
    model: PathBuf,
    runtime: PathBuf,
    lock_dir: PathBuf,
    commands: Option<Sender<Command>>,
    responses: Option<Receiver<Response>>,
    thread: Option<JoinHandle<()>>,
    stop: Option<Arc<AtomicBool>>,
    live: Option<Producer<f32>>,
    lock: Option<VoiceLock>,
    decimator: Decimator,
    /// 10 ms analysis of the 48 kHz voice: level and tilt.
    low: Biquad,
    high: Biquad,
    frame_energy: f32,
    frame_low: f32,
    frame_high: f32,
    frame_len: usize,
    /// Voiceprint decision. Starts true: let it through.
    open: bool,
    below: u32,
    /// Too-little-speech checks in a row.
    quiet: u32,
    /// The last few scores, and how many have arrived since the last reset.
    recent: [f32; SMOOTH],
    scored: usize,
    voiceprint_failed: bool,
    /// Gain the smoothing moves towards, and where it is.
    target: f32,
    gain: f32,
    attack: f32,
    release: f32,
    quiet_frames: u32,
    burst: Option<Burst>,
    starving: bool,
    starve_logged: Option<Instant>,
    source: MatchSource,
    speaking: bool,
    status: String,
    enrolling: bool,
    enroll_audio: Vec<f32>,
    /// Speech heard so far (16 kHz samples).
    enroll_speech: usize,
    enroll_levels: Vec<f32>,
    enroll_tilts: Vec<f32>,
    enroll_sent: bool,
    enroll_shown: usize,
    enrollment_result: Option<Result<Vec<f32>, String>>,
    enrollment_started: Option<Instant>,
    enrollment_peak: f32,
}

impl TargetVoiceGate {
    pub fn new() -> Self {
        Self {
            enabled: false,
            threshold: 0.42,
            strength: 0.8,
            floor_db: -(6.0 + 0.8 * 36.0),
            profile: None,
            reference: None,
            enrolled_level: None,
            enrolled_tilt: None,
            model: default_model_path(),
            runtime: default_runtime_path(),
            lock_dir: crate::voxlock::default_dir(),
            commands: None,
            responses: None,
            thread: None,
            stop: None,
            live: None,
            lock: None,
            decimator: Decimator::new(),
            low: Biquad::design(FilterKind::LowPass, 400.0, 0.0, 0.707, SAMPLE_RATE),
            high: Biquad::design(FilterKind::HighPass, 2_500.0, 0.0, 0.707, SAMPLE_RATE),
            frame_energy: 0.0,
            frame_low: 0.0,
            frame_high: 0.0,
            frame_len: 0,
            open: true,
            below: 0,
            quiet: 0,
            recent: [0.0; SMOOTH],
            scored: 0,
            voiceprint_failed: false,
            target: 1.0,
            gain: 1.0,
            // Open in 5 ms so a word is not softened; close a little slower,
            // over 25 ms, so a closing gate does not click or pump.
            attack: smooth_coeff(0.005, SAMPLE_RATE),
            release: smooth_coeff(0.025, SAMPLE_RATE),
            quiet_frames: 0,
            burst: None,
            starving: false,
            starve_logged: None,
            source: MatchSource::Off,
            speaking: false,
            status: String::new(),
            enrolling: false,
            enroll_audio: Vec::new(),
            enroll_speech: 0,
            enroll_levels: Vec::new(),
            enroll_tilts: Vec::new(),
            enroll_sent: false,
            enroll_shown: 0,
            enrollment_result: None,
            enrollment_started: None,
            enrollment_peak: 0.0,
        }
    }

    pub fn set(&mut self, params: &VoiceParams) {
        let enabled = params.mode == VoiceMode::MyVoice;
        self.threshold = params.target_threshold.clamp(0.2, 0.8);
        self.strength = params.strength.clamp(0.0, 1.0);
        self.floor_db = -(6.0 + self.strength * 36.0);
        if enabled != self.enabled {
            self.enabled = enabled;
            self.reset_decision();
            if !enabled {
                self.stop_live();
                if !self.enrolling {
                    self.stop_worker();
                }
            }
        }
        if enabled && self.profile.is_some() {
            self.ensure_worker();
            self.ensure_live();
            if self.status.is_empty() {
                self.status = "Listening for your voice".into();
            }
        } else if enabled && !self.enrolling && self.status.is_empty() {
            self.status = "Enroll your voice first".into();
        }
        self.sync_lock();
    }

    pub fn set_profile(&mut self, profile: &[f32]) {
        let parsed = parse_profile(profile);
        let voiceprint = parsed.voiceprint;
        if voiceprint == self.profile && parsed.reference == self.reference {
            return;
        }
        self.profile = voiceprint;
        self.reference = parsed.reference;
        self.enrolled_level = parsed.level_db;
        self.enrolled_tilt = parsed.tilt_db;
        // A new voice needs a new Voice Lock.
        self.lock = None;
        self.reset_decision();
        if let Some(commands) = self.commands.as_ref() {
            let _ = commands.send(Command::Profile(self.profile.clone()));
        }
        if self.enabled && self.profile.is_some() {
            self.status = "Listening for your voice".into();
            self.ensure_worker();
            self.ensure_live();
        } else if self.enabled {
            self.status = "Enroll your voice first".into();
            self.stop_live();
            if !self.enrolling {
                self.stop_worker();
            }
        }
        self.sync_lock();
    }

    /// Same number of samples out as in, with no delay.
    pub fn process(&mut self, input: &[f32], output: &mut [f32]) {
        if self.enrolling {
            output.copy_from_slice(input);
            self.enroll_block(input);
            self.poll_responses();
            return;
        }
        self.poll_responses();
        if !self.enabled || self.profile.is_none() {
            self.gain = 1.0;
            self.source = MatchSource::Off;
            output.copy_from_slice(input);
            return;
        }
        let lock_running = self
            .lock
            .as_ref()
            .map(|lock| lock.state() == LockState::Running)
            .unwrap_or(false);
        for (out, sample) in output.iter_mut().zip(input) {
            if let Some(value) = self.decimator.push_one(*sample) {
                if let Some(live) = self.live.as_mut() {
                    // A full queue means the worker is behind; drop, never wait.
                    let _ = live.push(value);
                }
                if lock_running {
                    if let Some(lock) = self.lock.as_mut() {
                        lock.push(value);
                    }
                }
            }
            if let Some((level, tilt)) = self.analyse(*sample) {
                self.decide_frame(level, tilt);
            }
            let coeff = if self.target > self.gain {
                self.attack
            } else {
                self.release
            };
            self.gain += (self.target - self.gain) * coeff;
            *out = sample * self.gain;
        }
    }

    /// True while My voice has turned the microphone down.
    pub fn muting(&self) -> bool {
        self.enabled && self.profile.is_some() && self.gain < 0.5
    }

    pub fn match_info(&self) -> MatchInfo {
        let openness = if self.gain >= 1.0 {
            1.0
        } else {
            1.0 - (lin_to_db(self.gain) / self.floor_db).clamp(0.0, 1.0)
        };
        MatchInfo {
            source: if self.enabled && self.profile.is_some() && !self.enrolling {
                self.source
            } else {
                MatchSource::Off
            },
            openness,
            speaking: self.speaking,
        }
    }

    pub fn start_enrollment(&mut self) {
        self.reset_decision();
        self.enrolling = true;
        self.lock = None;
        // One allocation up front; the recording never grows past it.
        self.enroll_audio = Vec::with_capacity(ENROLL_MAX);
        self.enroll_speech = 0;
        self.enroll_levels = Vec::with_capacity(ENROLL_MAX / crate::voxlock::FRAME);
        self.enroll_tilts = Vec::with_capacity(ENROLL_MAX / crate::voxlock::FRAME);
        self.enroll_sent = false;
        self.enroll_shown = 0;
        self.enrollment_result = None;
        self.stop_live();
        self.enrollment_started = Some(Instant::now());
        self.enrollment_peak = 0.0;
        self.status = "Listening… read the text aloud at your normal volume".into();
        self.ensure_worker();
    }

    /// Cancel an enrollment attempt without touching an existing profile or mode.
    pub fn cancel_enrollment(&mut self) {
        if !self.enrolling {
            return;
        }
        self.enrolling = false;
        self.enroll_audio = Vec::new();
        self.enroll_levels = Vec::new();
        self.enroll_tilts = Vec::new();
        self.enroll_sent = false;
        self.enrollment_result = None;
        self.reset_decision();
        self.status = if self.profile.is_some() {
            "Enrollment cancelled. Existing voice profile kept.".into()
        } else {
            "Enrollment cancelled.".into()
        };
        self.after_enrollment();
    }

    pub fn enrollment_info(&self) -> EnrollmentInfo {
        EnrollmentInfo {
            active: self.enrolling,
            speech_ms: (self.enroll_speech / 16).min(u32::MAX as usize) as u32,
            needed_ms: (ENROLL_SPEECH / 16) as u32,
            checking: self.enrolling && self.enroll_sent,
            elapsed_ms: self
                .enrollment_started
                .filter(|_| self.enrolling)
                .map(|started| started.elapsed().as_millis().min(u32::MAX as u128) as u32)
                .unwrap_or(0),
            peak: self.enrollment_peak,
        }
    }

    pub fn take_enrollment(&mut self) -> Option<Result<Vec<f32>, String>> {
        let result = self.enrollment_result.take();
        if let Some(Ok(profile)) = result.as_ref() {
            let packed = profile.clone();
            self.set_profile(&packed);
            self.status = "Voice enrolled".into();
        }
        result
    }

    pub fn status(&self) -> &str {
        &self.status
    }

    fn set_status(&mut self, status: &str) {
        if self.status != status {
            self.status.clear();
            self.status.push_str(status);
        }
    }

    /// One 48 kHz sample into the 10 ms analysis. At the end of each frame it
    /// returns the frame's level (dBFS) and tilt (low band over high band, dB).
    fn analyse(&mut self, sample: f32) -> Option<(f32, f32)> {
        let low = self.low.process(sample);
        let high = self.high.process(sample);
        self.frame_energy += sample * sample;
        self.frame_low += low * low;
        self.frame_high += high * high;
        self.frame_len += 1;
        if self.frame_len < FRAME_48K {
            return None;
        }
        let level = 10.0 * (self.frame_energy / FRAME_48K as f32).max(1.0e-12).log10();
        let tilt = 10.0 * ((self.frame_low + 1.0e-12) / (self.frame_high + 1.0e-12)).log10();
        self.frame_energy = 0.0;
        self.frame_low = 0.0;
        self.frame_high = 0.0;
        self.frame_len = 0;
        Some((level, tilt))
    }

    /// Sets the gain target for the next 10 ms.
    fn decide_frame(&mut self, level: f32, tilt: f32) {
        let floor_db = self.floor_db;
        let speech_floor = self
            .enrolled_level
            .map(|enrolled| (enrolled - 30.0).max(-60.0))
            .unwrap_or(-55.0);
        let speech = level > speech_floor;
        self.speaking = speech;

        // Is Voice Lock up to date?
        let (state, lag, processed, pushed, confidence) = match self.lock.as_ref() {
            Some(lock) => (
                Some(lock.state()),
                lock.lag(),
                lock.processed(),
                lock.pushed(),
                lock.confidence(),
            ),
            None => (None, 0, 0, 0, None),
        };
        let fresh = state == Some(LockState::Running) && lag <= STALE;
        if state == Some(LockState::Running) && !fresh {
            if !self.starving {
                self.starving = true;
                let due = self
                    .starve_logged
                    .map(|at| at.elapsed() >= Duration::from_secs(60))
                    .unwrap_or(true);
                if due {
                    self.starve_logged = Some(Instant::now());
                    log::warn!(
                        "Voice Lock is {} ms behind; My voice is using the voiceprint check until it catches up",
                        lag / 16
                    );
                }
            }
        } else if fresh {
            self.starving = false;
        }

        if !speech {
            self.quiet_frames = self.quiet_frames.saturating_add(1);
            if self.quiet_frames >= NEW_BURST_AFTER {
                self.burst = None;
            }
            self.update_status(state, fresh);
            // Quiet: hold the last decision.
            return;
        }
        self.quiet_frames = 0;
        let mut burst = self.burst.unwrap_or(Burst {
            start: pushed.saturating_sub(crate::voxlock::FRAME as u64),
            frames: 0,
            peak_db: f32::NEG_INFINITY,
            tilt_sum: 0.0,
            far: false,
            hold: 0,
            strong: 0,
        });
        burst.frames += 1;
        // Pre-gate: a burst that starts far quieter than you, and no bassier,
        // is someone across the room. Judged from its first 30 ms.
        if let (Some(enrolled), Some(enrolled_tilt)) = (self.enrolled_level, self.enrolled_tilt) {
            if burst.frames <= 3 {
                burst.peak_db = burst.peak_db.max(level);
                burst.tilt_sum += tilt;
            }
            if burst.frames == 3 {
                burst.far = burst.peak_db <= enrolled - FAR_DB
                    && burst.tilt_sum / 3.0 <= enrolled_tilt + FAR_TILT_MARGIN;
            }
        }

        // Loud enough to be you again (only matters for a far burst).
        let near = level >= self.enrolled_level.unwrap_or(0.0) - NEAR_DB;
        let target_db = if fresh {
            self.source = MatchSource::VoiceLock;
            // Voice Lock has judged at least 30 ms of this burst.
            let seen = processed >= burst.start + 3 * crate::voxlock::FRAME as u64;
            match (seen, confidence) {
                (true, Some(mut confidence)) => {
                    // Within one stretch of talking, Voice Lock now and then
                    // lets a frame of someone else through. Once it has heard
                    // someone else, stay down for a moment unless it is sure
                    // it hears you again.
                    if confidence <= 0.3 {
                        burst.hold = HOLD_FRAMES;
                        burst.strong = 0;
                    } else if burst.hold > 0 {
                        burst.strong = if confidence >= 0.8 { burst.strong + 1 } else { 0 };
                        if burst.strong >= RELEASE_FRAMES {
                            burst.hold = 0;
                        } else {
                            burst.hold -= 1;
                            confidence = 0.0;
                        }
                    }
                    if burst.far && confidence >= 0.5 && near {
                        burst.far = false;
                    }
                    if burst.far {
                        floor_db
                    } else {
                        floor_db * (1.0 - confidence)
                    }
                }
                // Not judged yet: let it through unless it is clearly far away.
                (false, _) => {
                    if burst.far {
                        floor_db
                    } else {
                        0.0
                    }
                }
                // Voice Lock heard only quiet: keep the last decision.
                (true, None) => lin_to_db(self.target).max(floor_db),
            }
        } else {
            self.source = match state {
                Some(LockState::Loading) => MatchSource::Starting,
                _ => MatchSource::Voiceprint,
            };
            if burst.far && near && self.open {
                burst.far = false;
            }
            if burst.far || !self.open {
                floor_db
            } else {
                0.0
            }
        };
        self.burst = Some(burst);
        self.target = db_to_lin(target_db);
        self.update_status(state, fresh);
    }

    fn update_status(&mut self, state: Option<LockState>, fresh: bool) {
        let down = self.target < 0.5;
        let status = match state {
            Some(LockState::Running) if fresh => {
                if down {
                    "Voice Lock: another voice, turned down"
                } else {
                    "Voice Lock: listening for your voice"
                }
            }
            Some(LockState::Running) => "Voice Lock is behind; using the voiceprint check",
            Some(LockState::Loading) => "Starting Voice Lock…",
            Some(LockState::Failed) => "Voice Lock is unavailable; using the voiceprint check",
            None if self.voiceprint_failed => return,
            None if down => "Another voice — microphone turned down",
            None if self.reference.is_none() => {
                "Listening for your voice. Enroll again to turn on Voice Lock."
            }
            None => "Listening for your voice",
        };
        self.set_status(status);
    }

    fn enroll_block(&mut self, input: &[f32]) {
        if !self.enroll_sent
            && self
                .enrollment_started
                .map(|started| started.elapsed() > ENROLL_TIMEOUT)
                .unwrap_or(false)
        {
            if self.enroll_speech >= ENROLL_MIN_SPEECH {
                self.send_enrollment();
            } else {
                let heard = self.enroll_speech as f32 / 16_000.0;
                self.fail_enrollment(format!(
                    "Enrollment heard only {heard:.0} s of clear speech. Try again closer to the microphone, or in a quieter room."
                ));
            }
            return;
        }
        for sample in input {
            if let Some(value) = self.decimator.push_one(*sample) {
                self.enrollment_peak = self.enrollment_peak.max(value.abs());
                if !self.enroll_sent && self.enroll_audio.len() < self.enroll_audio.capacity() {
                    self.enroll_audio.push(value);
                }
            }
            if let Some((level, tilt)) = self.analyse(*sample) {
                if !self.enroll_sent
                    && level > ENROLL_SPEECH_DB
                    && self.enroll_levels.len() < self.enroll_levels.capacity()
                {
                    self.enroll_speech += crate::voxlock::FRAME;
                    self.enroll_levels.push(level);
                    self.enroll_tilts.push(tilt);
                }
            }
        }
        if self.enroll_sent {
            return;
        }
        if self.enroll_speech >= ENROLL_SPEECH || self.enroll_audio.len() >= self.enroll_audio.capacity() {
            if self.enroll_speech >= ENROLL_MIN_SPEECH {
                self.send_enrollment();
            } else {
                self.fail_enrollment(
                    "Not enough clear speech was heard. Try again closer to the microphone.".into(),
                );
            }
            return;
        }
        let seconds = self.enroll_speech / 16_000;
        if seconds != self.enroll_shown {
            self.enroll_shown = seconds;
            self.status = format!(
                "Listening… {seconds} of {} seconds of speech",
                ENROLL_SPEECH / 16_000
            );
        }
    }

    fn send_enrollment(&mut self) {
        let audio = std::mem::take(&mut self.enroll_audio);
        let sent = self
            .commands
            .as_ref()
            .map(|sender| sender.send(Command::EnrollAll { audio }).is_ok())
            .unwrap_or(false);
        if sent {
            self.enroll_sent = true;
            self.status = "Got it. Building your voice profile…".into();
        } else {
            self.fail_enrollment("Voice engine is not ready. Try again.".into());
        }
    }

    fn ensure_worker(&mut self) {
        if self.commands.is_some() {
            return;
        }
        let (command_tx, command_rx) = mpsc::channel();
        let (response_tx, response_rx) = mpsc::channel();
        let model = self.model.clone();
        let runtime = self.runtime.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        self.thread = thread::Builder::new()
            .name("boombox-speaker".into())
            .spawn(move || worker(model, runtime, command_rx, response_tx, thread_stop))
            .ok();
        let _ = command_tx.send(Command::Profile(self.profile.clone()));
        self.commands = Some(command_tx);
        self.responses = Some(response_rx);
        self.stop = Some(stop);
    }

    fn stop_worker(&mut self) {
        self.live = None;
        self.commands.take();
        self.responses.take();
        if let Some(stop) = self.stop.take() {
            stop.store(true, Ordering::Relaxed);
        }
        self.thread.take();
    }

    /// Voice Lock runs while My voice is on with a profile that carries a
    /// reference voice, and not while enrolling.
    fn sync_lock(&mut self) {
        let wanted = self.enabled && !self.enrolling && self.profile.is_some();
        match (wanted, self.reference.as_ref(), self.lock.is_some()) {
            (true, Some(reference), false) => {
                self.lock = Some(VoiceLock::start(
                    self.lock_dir.clone(),
                    self.runtime.clone(),
                    reference.clone(),
                ));
                self.burst = None;
            }
            (false, _, true) | (_, None, true) => self.lock = None,
            _ => {}
        }
    }

    fn ensure_live(&mut self) {
        if self.live.is_some() || self.enrolling {
            return;
        }
        let Some(commands) = self.commands.as_ref() else {
            return;
        };
        let (producer, consumer) = RingBuffer::new(LIVE_RING);
        if commands.send(Command::Live(consumer)).is_ok() {
            self.live = Some(producer);
        }
    }

    fn stop_live(&mut self) {
        if self.live.take().is_some() {
            if let Some(commands) = self.commands.as_ref() {
                let _ = commands.send(Command::StopLive);
            }
        }
    }

    fn after_enrollment(&mut self) {
        if self.enabled && self.profile.is_some() {
            self.ensure_live();
        } else {
            self.stop_worker();
        }
        self.sync_lock();
    }

    fn reset_decision(&mut self) {
        self.decimator.reset();
        self.low.reset();
        self.high.reset();
        self.frame_energy = 0.0;
        self.frame_low = 0.0;
        self.frame_high = 0.0;
        self.frame_len = 0;
        self.open = true;
        self.below = 0;
        self.quiet = 0;
        self.scored = 0;
        self.target = 1.0;
        self.gain = 1.0;
        self.quiet_frames = 0;
        self.burst = None;
        self.starving = false;
        self.speaking = false;
    }

    fn poll_responses(&mut self) {
        let Some(responses) = self.responses.take() else {
            return;
        };
        let mut disconnected = false;
        loop {
            match responses.try_recv() {
                Ok(Response::Score(Ok(score))) => {
                    self.voiceprint_failed = false;
                    self.decide(score);
                }
                Ok(Response::Score(Err(err))) => {
                    // Without a working check, the microphone stays open.
                    self.open = true;
                    self.voiceprint_failed = true;
                    if self.lock.is_none() && self.status != err {
                        self.status = err;
                    }
                }
                Ok(Response::Enrollment(result)) => match result {
                    Ok((embeddings, reference)) => self.finish_enrollment(embeddings, reference),
                    Err(err) => self.fail_enrollment(err),
                },
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    disconnected = true;
                    self.commands.take();
                    self.thread.take();
                    self.live = None;
                    self.open = true;
                    self.status = "Speaker engine stopped".into();
                    break;
                }
            }
        }
        if !disconnected && self.commands.is_some() {
            self.responses = Some(responses);
        }
    }

    /// Let it through: the microphone starts open. Decisions use the average
    /// of the last few scores. It closes after two low averages in a row and
    /// opens again on a good average or a real pause.
    fn decide(&mut self, score: f32) {
        if score <= -1.5 {
            // Too little speech in the window. A gap between words does not
            // count; several quiet checks in a row are a real pause, and the
            // next voice starts open and is judged afresh.
            self.quiet = (self.quiet + 1).min(PAUSE_AFTER);
            if self.quiet >= PAUSE_AFTER {
                self.open = true;
                self.below = 0;
                self.scored = 0;
            }
            return;
        }
        self.quiet = 0;
        self.recent[self.scored % SMOOTH] = score;
        self.scored += 1;
        if self.scored < SMOOTH {
            return;
        }
        let mean = self.recent.iter().sum::<f32>() / SMOOTH as f32;
        // At the default threshold (0.42): open at 0.22, close below 0.12.
        // The owner's own averages sat above 0.2; the stand-in voices below 0.1.
        let open_at = (self.threshold * 0.52).clamp(0.10, 0.40);
        let close_at = (self.threshold * 0.29).clamp(0.05, 0.25);
        if mean >= open_at {
            self.open = true;
            self.below = 0;
        } else if mean < close_at {
            self.below = (self.below + 1).min(CLOSE_AFTER);
            if self.below >= CLOSE_AFTER {
                self.open = false;
            }
        }
        // Between the two: keep the current state, so it does not flutter.
    }

    fn finish_enrollment(&mut self, embeddings: Vec<Vec<f32>>, reference: Vec<f32>) {
        if embeddings.len() < ENROLL_MIN_WINDOWS {
            self.fail_enrollment(
                "Could not hear enough clear speech. Try again in a quieter room.".into(),
            );
            return;
        }
        let consistency = consistency(&embeddings);
        let Some(voiceprint) = robust_centroid(&embeddings) else {
            self.fail_enrollment(
                "The samples did not form a usable profile. Try again in a quieter room.".into(),
            );
            return;
        };
        let level = median(&mut self.enroll_levels).unwrap_or(-30.0);
        let tilt = median(&mut self.enroll_tilts).unwrap_or(0.0);
        let mut packed = voiceprint;
        packed.extend_from_slice(&[PROFILE_MARK, level, tilt, 0.0]);
        packed.extend_from_slice(&reference);
        packed.resize(PROFILE_LEN, 0.0);
        self.status = if consistency < MIN_CONSISTENCY {
            format!("Profile saved from the best matching speech (match {consistency:.2}).")
        } else {
            format!("Voice profile ready (match {consistency:.2}).")
        };
        log::info!(
            "My voice enrolled: {} voiceprint windows, match {consistency:.2}, level {level:.1} dB, tilt {tilt:.1} dB",
            embeddings.len()
        );
        self.enrolling = false;
        self.enroll_sent = false;
        self.enrollment_result = Some(Ok(packed));
        self.after_enrollment();
    }

    fn fail_enrollment(&mut self, message: String) {
        self.enrolling = false;
        self.enroll_sent = false;
        self.enroll_audio = Vec::new();
        self.enrollment_result = Some(Err(message.clone()));
        self.status = message;
        self.after_enrollment();
    }
}

impl Default for TargetVoiceGate {
    fn default() -> Self {
        Self::new()
    }
}

struct ParsedProfile {
    voiceprint: Option<Vec<f32>>,
    level_db: Option<f32>,
    tilt_db: Option<f32>,
    reference: Option<Vec<f32>>,
}

/// Reads a saved profile. A bare voiceprint (256 numbers) is from before
/// Voice Lock: it works, with the voiceprint check only.
fn parse_profile(profile: &[f32]) -> ParsedProfile {
    let voiceprint = normalize(profile.get(..EMBEDDING_DIM).unwrap_or(profile).to_vec());
    if profile.len() == PROFILE_LEN && profile[EMBEDDING_DIM] == PROFILE_MARK {
        let extra = &profile[EMBEDDING_DIM..EMBEDDING_DIM + 4];
        return ParsedProfile {
            voiceprint,
            level_db: extra[1].is_finite().then_some(extra[1]),
            tilt_db: extra[2].is_finite().then_some(extra[2]),
            reference: Some(profile[EMBEDDING_DIM + 4..].to_vec()),
        };
    }
    ParsedProfile {
        voiceprint,
        level_db: None,
        tilt_db: None,
        reference: None,
    }
}

fn median(values: &mut [f32]) -> Option<f32> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(|a, b| a.total_cmp(b));
    Some(values[values.len() / 2])
}

/// The three seconds of the enrollment with the most speech, for Voice Lock.
fn best_reference(audio: &[f32]) -> Vec<f32> {
    let frame = crate::voxlock::FRAME;
    let span = REFERENCE_SAMPLES / frame;
    let frames: Vec<(u32, f32)> = audio
        .chunks_exact(frame)
        .map(|chunk| {
            let energy = chunk.iter().map(|s| s * s).sum::<f32>();
            let level = 10.0 * (energy / frame as f32).max(1.0e-12).log10();
            (u32::from(level > ENROLL_SPEECH_DB), energy)
        })
        .collect();
    let mut start = 0;
    if frames.len() > span {
        let (mut count, mut energy) = frames[..span]
            .iter()
            .fold((0u32, 0.0f32), |(c, e), (v, x)| (c + v, e + x));
        let mut best = (count, energy, 0usize);
        for at in span..frames.len() {
            count = count + frames[at].0 - frames[at - span].0;
            energy += frames[at].1 - frames[at - span].1;
            if (count, energy) > (best.0, best.1) {
                best = (count, energy, at + 1 - span);
            }
        }
        start = best.2;
    }
    let from = start * frame;
    let mut reference = audio[from..(from + REFERENCE_SAMPLES).min(audio.len())].to_vec();
    reference.resize(REFERENCE_SAMPLES, 0.0);
    reference
}

fn normalize(mut values: Vec<f32>) -> Option<Vec<f32>> {
    if values.len() != EMBEDDING_DIM || values.iter().any(|value| !value.is_finite()) {
        return None;
    }
    let norm = values.iter().map(|value| value * value).sum::<f32>().sqrt();
    if norm <= 1.0e-6 {
        return None;
    }
    for value in &mut values {
        *value /= norm;
    }
    Some(values)
}

fn centroid(samples: &[Vec<f32>]) -> Option<Vec<f32>> {
    let mut sum = vec![0.0; EMBEDDING_DIM];
    for sample in samples {
        for (total, value) in sum.iter_mut().zip(sample) {
            *total += value;
        }
    }
    for value in &mut sum {
        *value /= samples.len() as f32;
    }
    normalize(sum)
}

fn robust_centroid(samples: &[Vec<f32>]) -> Option<Vec<f32>> {
    if samples.len() <= 2 || consistency(samples) >= MIN_CONSISTENCY {
        return centroid(samples);
    }
    // One sample can be affected by coughing, a door, or a phone buzzing.
    // Keep the two closest embeddings instead of rejecting the whole attempt.
    let mut best = (0usize, 1usize, -1.0f32);
    for at in 0..samples.len() {
        for other in (at + 1)..samples.len() {
            let score = cosine(&samples[at], &samples[other]);
            if score > best.2 {
                best = (at, other, score);
            }
        }
    }
    centroid(&[samples[best.0].clone(), samples[best.1].clone()])
}

fn consistency(samples: &[Vec<f32>]) -> f32 {
    let mut total = 0.0;
    let mut pairs = 0;
    for (at, sample) in samples.iter().enumerate() {
        for other in &samples[at + 1..] {
            total += cosine(sample, other);
            pairs += 1;
        }
    }
    if pairs == 0 {
        1.0
    } else {
        total / pairs as f32
    }
}

fn cosine(left: &[f32], right: &[f32]) -> f32 {
    left.iter()
        .zip(right)
        .map(|(a, b)| a * b)
        .sum::<f32>()
        .clamp(-1.0, 1.0)
}

fn default_model_path() -> PathBuf {
    if let Some(path) = std::env::var_os("BOOMBOX_SPEAKER_MODEL") {
        return PathBuf::from(path);
    }
    std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("models")
        .join("voxceleb_resnet34_LM.onnx")
}

fn default_runtime_path() -> PathBuf {
    if let Some(path) = std::env::var_os("ORT_DYLIB_PATH") {
        return PathBuf::from(path);
    }
    let base = std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."));
    let direct = if cfg!(windows) {
        base.join("onnxruntime.dll")
    } else {
        base.join("libonnxruntime.so")
    };
    if direct.is_file() {
        direct
    } else if cfg!(windows) {
        base.join("lib").join("onnxruntime.dll")
    } else {
        base.join("lib").join("libonnxruntime.so")
    }
}

const FRAME_LENGTH: usize = 400;
const FRAME_SHIFT: usize = 160;
const PADDED_LENGTH: usize = 512;
const N_FREQS: usize = PADDED_LENGTH / 2 + 1;
const N_FFT_BINS: usize = PADDED_LENGTH / 2;
const N_MELS: usize = 80;

fn fbank(samples: &[f32]) -> Vec<[f32; N_MELS]> {
    if samples.len() < FRAME_LENGTH {
        return Vec::new();
    }
    let n_frames = 1 + (samples.len() - FRAME_LENGTH) / FRAME_SHIFT;
    let window = hamming();
    let mel = mel_filterbank();
    let fft = RealFftPlanner::<f64>::new().plan_fft_forward(PADDED_LENGTH);
    let mut input = fft.make_input_vec();
    let mut spectrum = fft.make_output_vec();
    let mut power = [0.0_f64; N_FREQS];
    let mut features = vec![[0.0_f64; N_MELS]; n_frames];
    for (index, feature) in features.iter_mut().enumerate() {
        let frame = &samples[index * FRAME_SHIFT..index * FRAME_SHIFT + FRAME_LENGTH];
        for (into, sample) in input.iter_mut().zip(frame) {
            *into = f64::from(*sample) * 32_768.0;
        }
        input[FRAME_LENGTH..].fill(0.0);
        let offset = input[..FRAME_LENGTH].iter().sum::<f64>() / FRAME_LENGTH as f64;
        for value in &mut input[..FRAME_LENGTH] {
            *value -= offset;
        }
        for at in (1..FRAME_LENGTH).rev() {
            input[at] -= 0.97 * input[at - 1];
        }
        input[0] -= 0.97 * input[0];
        for (value, weight) in input[..FRAME_LENGTH].iter_mut().zip(window) {
            *value *= f64::from(*weight);
        }
        let _ = fft.process(&mut input, &mut spectrum);
        for (bin, value) in power.iter_mut().zip(&spectrum) {
            *bin = value.norm_sqr();
        }
        for (out, filter) in feature.iter_mut().zip(mel) {
            let energy: f64 = power[..N_FFT_BINS]
                .iter()
                .zip(filter)
                .map(|(p, w)| p * w)
                .sum();
            *out = energy.max(f32::EPSILON as f64).ln();
        }
    }
    let mut mean = [0.0_f64; N_MELS];
    for feature in &features {
        for (sum, value) in mean.iter_mut().zip(feature) {
            *sum += value;
        }
    }
    features
        .iter()
        .map(|feature| {
            std::array::from_fn(|bin| (feature[bin] - mean[bin] / n_frames as f64) as f32)
        })
        .collect()
}

fn hamming() -> &'static [f32; FRAME_LENGTH] {
    static WINDOW: OnceLock<[f32; FRAME_LENGTH]> = OnceLock::new();
    WINDOW.get_or_init(|| {
        std::array::from_fn(|n| {
            let phase = std::f64::consts::TAU * n as f64 / (FRAME_LENGTH - 1) as f64;
            (0.54 - 0.46 * phase.cos()) as f32
        })
    })
}

fn mel_filterbank() -> &'static Vec<[f64; N_FFT_BINS]> {
    static FILTERS: OnceLock<Vec<[f64; N_FFT_BINS]>> = OnceLock::new();
    FILTERS.get_or_init(|| {
        let hz_to_mel = |hz: f64| 1127.0 * (1.0 + hz / 700.0).ln();
        let bin_width = 16_000.0 / PADDED_LENGTH as f64;
        let mel_low = hz_to_mel(20.0);
        let mel_high = hz_to_mel(8_000.0);
        let mel_delta = (mel_high - mel_low) / (N_MELS + 1) as f64;
        (0..N_MELS)
            .map(|filter| {
                let left = mel_low + filter as f64 * mel_delta;
                let center = left + mel_delta;
                let right = center + mel_delta;
                std::array::from_fn(|bin| {
                    let mel = hz_to_mel(bin_width * bin as f64);
                    if mel <= left || mel >= right {
                        0.0
                    } else if mel <= center {
                        (mel - left) / (center - left)
                    } else {
                        (right - mel) / (right - center)
                    }
                })
            })
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn closed_gate() -> TargetVoiceGate {
        let mut gate = TargetVoiceGate::new();
        for _ in 0..SMOOTH + 1 {
            gate.decide(0.0);
        }
        assert!(!gate.open);
        gate
    }

    #[test]
    fn starts_open_and_closes_only_after_two_low_averages() {
        let mut gate = TargetVoiceGate::new();
        assert!(gate.open);
        for _ in 0..SMOOTH {
            gate.decide(0.0);
        }
        assert!(gate.open, "one low average is not enough");
        gate.decide(0.0);
        assert!(!gate.open, "two low averages in a row close it");
    }

    #[test]
    fn one_noisy_low_score_does_not_mute_you() {
        let mut gate = TargetVoiceGate::new();
        for score in [0.3, 0.3, 0.3, 0.3, 0.3, 0.0, 0.3, 0.3, 0.0, 0.3] {
            gate.decide(score);
            assert!(gate.open);
        }
    }

    #[test]
    fn your_voice_opens_it_again() {
        let mut gate = closed_gate();
        gate.decide(0.9);
        assert!(!gate.open, "one good score does not outweigh the average");
        gate.decide(0.9);
        assert!(gate.open);
    }

    #[test]
    fn only_a_real_pause_opens_it_again() {
        let mut gate = closed_gate();
        for _ in 0..PAUSE_AFTER - 1 {
            gate.decide(-2.0);
        }
        assert!(!gate.open, "a short gap between words is not a pause");
        gate.decide(-2.0);
        assert!(gate.open, "a real pause lets the next voice through");
    }

    #[test]
    fn a_gap_between_words_does_not_reset_the_count() {
        let mut gate = TargetVoiceGate::new();
        for _ in 0..SMOOTH {
            gate.decide(0.0);
        }
        gate.decide(-2.0);
        gate.decide(0.0);
        assert!(!gate.open);
    }

    #[test]
    fn an_in_between_average_keeps_the_current_state() {
        let mut gate = TargetVoiceGate::new();
        for _ in 0..SMOOTH * 2 {
            gate.decide(0.17);
        }
        assert!(gate.open);
        let mut gate = closed_gate();
        for _ in 0..SMOOTH * 2 {
            gate.decide(0.17);
        }
        assert!(!gate.open);
    }

    #[test]
    fn audio_is_not_delayed() {
        let mut gate = TargetVoiceGate::new();
        gate.enabled = true;
        let mut profile = vec![0.0; EMBEDDING_DIM];
        profile[0] = 1.0;
        gate.profile = normalize(profile);
        let mut input = vec![0.0f32; 480];
        input[10] = 0.5;
        let mut output = vec![0.0f32; 480];
        gate.process(&input, &mut output);
        assert_eq!(output[10], 0.5);
        assert!(output.iter().enumerate().all(|(at, v)| at == 10 || *v == 0.0));
    }

    fn tone(hz: f32, db: f32, seconds: f32) -> Vec<f32> {
        let amp = db_to_lin(db) * 2f32.sqrt();
        (0..(seconds * SAMPLE_RATE) as usize)
            .map(|n| amp * (std::f32::consts::TAU * hz * n as f32 / SAMPLE_RATE).sin())
            .collect()
    }

    fn enrolled_gate() -> TargetVoiceGate {
        let mut gate = TargetVoiceGate::new();
        gate.enabled = true;
        let mut profile = vec![0.0; EMBEDDING_DIM];
        profile[0] = 1.0;
        gate.profile = normalize(profile);
        gate.enrolled_level = Some(-20.0);
        gate.enrolled_tilt = Some(12.0);
        gate
    }

    fn run(gate: &mut TargetVoiceGate, input: &[f32]) -> Vec<f32> {
        let mut output = vec![0.0; input.len()];
        for (block_in, block_out) in input.chunks(480).zip(output.chunks_mut(480)) {
            gate.process(block_in, block_out);
        }
        output
    }

    fn level(x: &[f32]) -> f32 {
        lin_to_db((x.iter().map(|v| v * v).sum::<f32>() / x.len() as f32).sqrt())
    }

    #[test]
    fn a_thin_quiet_voice_far_away_is_turned_down_at_once() {
        let mut gate = enrolled_gate();
        let far = tone(3_000.0, -45.0, 0.5);
        let out = run(&mut gate, &far);
        // Judged from its first 30 ms; fully down well within 100 ms.
        let late = &out[(0.1 * SAMPLE_RATE) as usize..];
        assert!(level(late) < level(&far[(0.1 * SAMPLE_RATE) as usize..]) - 25.0);
    }

    #[test]
    fn your_own_level_is_never_turned_down_by_the_level_check() {
        let mut gate = enrolled_gate();
        let voice = tone(200.0, -22.0, 0.5);
        let out = run(&mut gate, &voice);
        assert!((level(&out) - level(&voice)).abs() < 0.01);
    }

    #[test]
    fn a_soft_start_opens_when_you_get_louder() {
        let mut gate = enrolled_gate();
        let mut speech = tone(3_000.0, -45.0, 0.1);
        speech.extend(tone(200.0, -22.0, 0.4));
        let out = run(&mut gate, &speech);
        let tail = (0.3 * SAMPLE_RATE) as usize;
        assert!((level(&out[tail..]) - level(&speech[tail..])).abs() < 0.1);
    }

    #[test]
    fn a_missing_voice_lock_falls_back_without_blocking_audio() {
        let mut gate = enrolled_gate();
        gate.reference = Some(vec![0.0; REFERENCE_SAMPLES]);
        gate.lock_dir = PathBuf::from("no such folder");
        gate.runtime = PathBuf::from("no such runtime");
        gate.model = PathBuf::from("no such model");
        gate.set(&VoiceParams {
            mode: VoiceMode::MyVoice,
            ..VoiceParams::default()
        });
        assert!(gate.lock.is_some());
        let voice = tone(200.0, -22.0, 0.05);
        let started = Instant::now();
        let mut source = MatchSource::Off;
        while started.elapsed() < Duration::from_secs(5) {
            let out = run(&mut gate, &voice);
            assert!((level(&out) - level(&voice)).abs() < 0.01, "audio passes meanwhile");
            source = gate.match_info().source;
            if source == MatchSource::Voiceprint {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(source, MatchSource::Voiceprint);
    }

    #[test]
    fn profiles_carry_level_tilt_and_voice() {
        let mut raw = vec![0.0; PROFILE_LEN];
        raw[0] = 2.0;
        raw[EMBEDDING_DIM] = PROFILE_MARK;
        raw[EMBEDDING_DIM + 1] = -21.0;
        raw[EMBEDDING_DIM + 2] = 9.0;
        raw[EMBEDDING_DIM + 4] = 0.25;
        let parsed = parse_profile(&raw);
        assert_eq!(parsed.voiceprint.as_ref().unwrap()[0], 1.0);
        assert_eq!(parsed.level_db, Some(-21.0));
        assert_eq!(parsed.tilt_db, Some(9.0));
        assert_eq!(parsed.reference.as_ref().unwrap()[0], 0.25);
        // A bare voiceprint from before Voice Lock still works.
        let old = parse_profile(&raw[..EMBEDDING_DIM]);
        assert!(old.voiceprint.is_some() && old.reference.is_none() && old.level_db.is_none());
    }

    #[test]
    fn the_voice_lock_reference_is_the_part_with_the_most_speech() {
        let mut audio = vec![0.0f32; 16_000 * 10];
        for (n, sample) in audio[16_000 * 5..16_000 * 8].iter_mut().enumerate() {
            *sample = 0.1 * (n as f32 * 0.05).sin();
        }
        let reference = best_reference(&audio);
        assert_eq!(reference.len(), REFERENCE_SAMPLES);
        let speech = reference.chunks(160).filter(|c| c.iter().any(|s| s.abs() > 0.01)).count();
        assert!(speech >= 295, "only {speech} of 300 frames are speech");
    }

    #[test]
    fn profiles_are_unit_length_and_reject_the_wrong_dimension() {
        let mut profile = vec![0.0; EMBEDDING_DIM];
        profile[0] = 3.0;
        profile[1] = 4.0;
        let normalized = normalize(profile).unwrap();
        assert!((normalized[0] - 0.6).abs() < 1.0e-6);
        assert!((normalized[1] - 0.8).abs() < 1.0e-6);
        assert!(normalize(vec![1.0; 2]).is_none());
    }

    #[test]
    fn centroid_averages_voice_samples() {
        let mut first = vec![0.0; EMBEDDING_DIM];
        first[0] = 1.0;
        let mut second = vec![0.0; EMBEDDING_DIM];
        second[1] = 1.0;
        let mean = centroid(&[first, second]).unwrap();
        assert!((mean[0] - mean[1]).abs() < 1.0e-6);
        assert_eq!(consistency(&[vec![1.0, 0.0], vec![1.0, 0.0]]), 1.0);
    }

    #[test]
    fn short_or_silent_windows_have_no_embedding() {
        assert!(fbank(&[0.0; 100]).is_empty());
    }

    #[test]
    #[ignore]
    fn bundled_speaker_model_runs() {
        let model = default_model_path();
        let runtime = default_runtime_path();
        let mut speaker = SpeakerModel::load(&model, &runtime).expect("bundled model loads");
        let window: Vec<f32> = (0..16_000)
            .map(|n| {
                0.4 * (std::f32::consts::TAU * 180.0 * n as f32 / 16_000.0).sin()
                    + 0.2 * (std::f32::consts::TAU * 360.0 * n as f32 / 16_000.0).sin()
                    + 0.03 * (std::f32::consts::TAU * 1_000.0 * n as f32 / 16_000.0).sin()
            })
            .collect();
        assert!(speaker.embed(&window).unwrap().is_some());
    }
}
