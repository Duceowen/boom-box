// Copyright (C) 2026 BoomBox contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! My Voice: a voiceprint check on the microphone.
//!
//! Your audio is never held back. Every sample goes out as soon as the noise
//! model has cleaned it. On a separate thread, a speaker model compares the
//! last half second of the microphone with your enrolled voiceprint, ten times
//! a second. When the average of the last five checks looks like a different
//! voice twice in a row, the microphone fades down. When it hears you again,
//! or the room goes quiet, it opens.
//!
//! The trade-off is chosen on purpose: when someone else starts talking after
//! a pause, roughly the first half second of them gets through before the
//! check can tell. In exchange, you are never clipped and the mode adds no
//! delay of its own.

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

use crate::{db_to_lin, smooth_coeff, VoiceMode, VoiceParams, SAMPLE_RATE};

const MODEL_BYTES: u64 = 26_530_309;
const EMBEDDING_DIM: usize = 256;
/// Each check looks at the last half second of 16 kHz audio, the same length
/// as one enrollment sample, so live scores compare like with like.
const WINDOW: usize = 8_000;
/// A check every 100 ms (16 kHz samples).
const HOP: usize = 1_600;
const ENROLL_WINDOW: usize = 8_000;
/// Six half-second samples make the voiceprint.
const ENROLL_SAMPLES: usize = 6;
const ENROLL_TIMEOUT: Duration = Duration::from_secs(45);
const MIN_CONSISTENCY: f32 = 0.20;
/// Live audio queued for the worker (2 s at 16 kHz). If the worker falls
/// behind, new samples are dropped rather than the audio thread waiting.
const LIVE_RING: usize = 32_000;
// The decision rule below was tuned by replaying recorded scores: the
// owner's headset recordings against their own voiceprint, and three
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

/// Load ONNX Runtime once for the process.
fn init_ort(runtime: &Path) -> Result<(), String> {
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
    pub good: u32,
    pub rejected: u32,
    pub elapsed_ms: u32,
    pub peak: f32,
}

enum Command {
    /// The voiceprint to compare against, or none.
    Profile(Option<Vec<f32>>),
    /// Start reading live 16 kHz microphone audio from this queue.
    Live(Consumer<f32>),
    StopLive,
    Enroll { window: Vec<f32> },
}

#[derive(Debug)]
enum Response {
    /// Cosine match with the voiceprint, or -2 when there was too little
    /// speech in the window to judge.
    Score(Result<f32, String>),
    Enrollment(Result<Option<Vec<f32>>, String>),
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
            Ok(Command::Enroll { window: sample }) => {
                let result = slot.get().and_then(|speaker| speaker.embed(&sample));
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
        let result = slot.get().and_then(|speaker| {
            speaker.embed(&contiguous).map(|embedding| {
                embedding
                    .as_ref()
                    .map(|value| cosine(voiceprint, value))
                    .unwrap_or(-2.0)
            })
        });
        let _ = responses.send(Response::Score(result));
    }
}

pub struct TargetVoiceGate {
    enabled: bool,
    threshold: f32,
    strength: f32,
    profile: Option<Vec<f32>>,
    model: PathBuf,
    runtime: PathBuf,
    commands: Option<Sender<Command>>,
    responses: Option<Receiver<Response>>,
    thread: Option<JoinHandle<()>>,
    stop: Option<Arc<AtomicBool>>,
    live: Option<Producer<f32>>,
    downsample: [f32; 3],
    downsample_count: usize,
    /// True while the microphone is passing. Starts true: let it through.
    open: bool,
    below: u32,
    /// Too-little-speech checks in a row.
    quiet: u32,
    /// The last few scores, and how many have arrived since the last reset.
    recent: [f32; SMOOTH],
    scored: usize,
    gain: f32,
    attack: f32,
    release: f32,
    status: String,
    enrolling: bool,
    enrollment: Vec<f32>,
    enrollment_pending: usize,
    enrollment_embeddings: Vec<Vec<f32>>,
    enrollment_result: Option<Result<Vec<f32>, String>>,
    enrollment_active: bool,
    enrollment_good: usize,
    enrollment_rejected: usize,
    enrollment_started: Option<Instant>,
    enrollment_peak: f32,
}

impl TargetVoiceGate {
    pub fn new() -> Self {
        Self {
            enabled: false,
            threshold: 0.42,
            strength: 0.8,
            profile: None,
            model: default_model_path(),
            runtime: default_runtime_path(),
            commands: None,
            responses: None,
            thread: None,
            stop: None,
            live: None,
            downsample: [0.0; 3],
            downsample_count: 0,
            open: true,
            below: 0,
            quiet: 0,
            recent: [0.0; SMOOTH],
            scored: 0,
            gain: 1.0,
            // Open in 5 ms so a word is not softened; close over 30 ms.
            attack: smooth_coeff(0.005, SAMPLE_RATE),
            release: smooth_coeff(0.030, SAMPLE_RATE),
            status: String::new(),
            enrolling: false,
            enrollment: Vec::with_capacity(ENROLL_WINDOW),
            enrollment_pending: 0,
            enrollment_embeddings: Vec::with_capacity(ENROLL_SAMPLES),
            enrollment_result: None,
            enrollment_active: false,
            enrollment_good: 0,
            enrollment_rejected: 0,
            enrollment_started: None,
            enrollment_peak: 0.0,
        }
    }

    pub fn set(&mut self, params: &VoiceParams) {
        let enabled = params.mode == VoiceMode::MyVoice;
        self.threshold = params.target_threshold.clamp(0.2, 0.8);
        self.strength = params.strength.clamp(0.0, 1.0);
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
    }

    pub fn set_profile(&mut self, profile: &[f32]) {
        // Older profiles carry three seconds of audio after the voiceprint
        // for a model that is no longer used. Only the voiceprint matters.
        let voiceprint = profile.get(..EMBEDDING_DIM).unwrap_or(profile);
        let normalized = normalize(voiceprint.to_vec());
        if normalized == self.profile {
            return;
        }
        self.profile = normalized;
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
    }

    /// Same number of samples out as in, with no delay.
    pub fn process(&mut self, input: &[f32], output: &mut [f32]) {
        if self.enrolling {
            output.copy_from_slice(input);
            if self
                .enrollment_started
                .map(|started| started.elapsed() > ENROLL_TIMEOUT)
                .unwrap_or(false)
            {
                let good = self.enrollment_good;
                self.fail_enrollment(format!(
                    "Enrollment timed out with {good}/{ENROLL_SAMPLES} good samples. Try again in a quiet room."
                ));
                return;
            }
            for sample in input {
                if let Some(value) = self.decimate(*sample) {
                    self.accept_enrollment_sample(value);
                }
            }
            self.poll_responses();
            return;
        }
        self.poll_responses();
        if !self.enabled || self.profile.is_none() {
            self.gain = 1.0;
            output.copy_from_slice(input);
            return;
        }
        for sample in input {
            if let Some(value) = self.decimate(*sample) {
                if let Some(live) = self.live.as_mut() {
                    // A full queue means the worker is behind; drop, never wait.
                    let _ = live.push(value);
                }
            }
        }
        let closed = db_to_lin(-(6.0 + self.strength * 36.0));
        let target = if self.open { 1.0 } else { closed };
        for (out, sample) in output.iter_mut().zip(input) {
            let coeff = if target > self.gain {
                self.attack
            } else {
                self.release
            };
            self.gain += (target - self.gain) * coeff;
            *out = sample * self.gain;
        }
    }

    /// True while the voiceprint check has turned the microphone down.
    pub fn muting(&self) -> bool {
        self.enabled && !self.open
    }

    pub fn start_enrollment(&mut self) {
        self.reset_decision();
        self.enrolling = true;
        self.enrollment.clear();
        self.enrollment_pending = 0;
        self.enrollment_embeddings.clear();
        self.enrollment_result = None;
        self.stop_live();
        self.enrollment_active = true;
        self.enrollment_good = 0;
        self.enrollment_rejected = 0;
        self.enrollment_started = Some(Instant::now());
        self.enrollment_peak = 0.0;
        self.status = format!("Listening… say something normally (0/{ENROLL_SAMPLES} good samples)");
        self.ensure_worker();
    }

    /// Cancel an enrollment attempt without touching an existing profile or mode.
    pub fn cancel_enrollment(&mut self) {
        if !self.enrolling {
            return;
        }
        self.enrolling = false;
        self.enrollment_active = false;
        self.enrollment.clear();
        self.enrollment_pending = 0;
        self.enrollment_embeddings.clear();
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
            active: self.enrollment_active,
            good: self.enrollment_good as u32,
            rejected: self.enrollment_rejected as u32,
            elapsed_ms: self
                .enrollment_started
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
    }

    fn reset_decision(&mut self) {
        self.downsample_count = 0;
        self.open = true;
        self.below = 0;
        self.quiet = 0;
        self.scored = 0;
        self.gain = 1.0;
    }

    /// Averages each three 48 kHz samples into one 16 kHz sample.
    fn decimate(&mut self, sample: f32) -> Option<f32> {
        self.downsample[self.downsample_count] = sample;
        self.downsample_count += 1;
        if self.downsample_count < 3 {
            return None;
        }
        self.downsample_count = 0;
        Some((self.downsample[0] + self.downsample[1] + self.downsample[2]) / 3.0)
    }

    fn accept_enrollment_sample(&mut self, value: f32) {
        self.enrollment_peak = self.enrollment_peak.max(value.abs());
        self.enrollment.push(value);
        if self.enrollment.len() < ENROLL_WINDOW {
            return;
        }
        let window = std::mem::take(&mut self.enrollment);
        let rms = (window.iter().map(|s| s * s).sum::<f32>() / window.len() as f32).sqrt();
        if rms < 0.0015 {
            self.enrollment_rejected += 1;
            self.status = format!(
                "Too quiet — move closer or speak up. {} good, {} skipped.",
                self.enrollment_good, self.enrollment_rejected
            );
            return;
        }
        let sent = self
            .commands
            .as_ref()
            .map(|sender| sender.send(Command::Enroll { window }).is_ok())
            .unwrap_or(false);
        if sent {
            self.enrollment_pending += 1;
            let step = (self.enrollment_good + self.enrollment_pending).min(ENROLL_SAMPLES);
            self.status =
                format!("Listening… keep talking naturally ({step}/{ENROLL_SAMPLES} good)");
        } else {
            self.enrollment_rejected += 1;
            self.status = "Voice engine is not ready. Try again.".into();
        }
    }

    fn poll_responses(&mut self) {
        let Some(responses) = self.responses.take() else {
            return;
        };
        let mut disconnected = false;
        loop {
            match responses.try_recv() {
                Ok(Response::Score(Ok(score))) => {
                    let was_open = self.open;
                    self.decide(score);
                    if self.open != was_open {
                        self.status = if self.open {
                            "Listening for your voice".into()
                        } else {
                            "Another voice — microphone turned down".into()
                        };
                    }
                }
                Ok(Response::Score(Err(err))) => {
                    // Without a working check, the microphone stays open.
                    self.open = true;
                    if self.status != err {
                        self.status = err;
                    }
                }
                Ok(Response::Enrollment(result)) => {
                    self.enrollment_pending = self.enrollment_pending.saturating_sub(1);
                    match result {
                        Ok(Some(embedding)) => {
                            self.enrollment_embeddings.push(embedding);
                            self.enrollment_good = self.enrollment_embeddings.len();
                            let step = self.enrollment_good.min(ENROLL_SAMPLES);
                            self.status = format!(
                                "Good sample {step}/{ENROLL_SAMPLES}. Keep talking naturally."
                            );
                            if self.enrollment_good >= ENROLL_SAMPLES && self.enrollment_pending == 0 {
                                self.finish_enrollment();
                            }
                        }
                        Ok(None) => {
                            self.enrollment_rejected += 1;
                            self.status = format!(
                                "Could not hear a clear voice there. {} good, {} skipped. Keep talking.",
                                self.enrollment_good, self.enrollment_rejected
                            );
                        }
                        Err(err) => self.fail_enrollment(err),
                    }
                }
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

    fn finish_enrollment(&mut self) {
        let consistency = consistency(&self.enrollment_embeddings);
        let Some(profile) = robust_centroid(&self.enrollment_embeddings) else {
            self.fail_enrollment(
                "The samples did not form a usable profile. Try again in a quieter room.".into(),
            );
            return;
        };
        if consistency < MIN_CONSISTENCY {
            // Keep the best matching subset instead of discarding the attempt.
            self.status = format!(
                "Profile saved from the best matching samples (match {:.2}).",
                consistency
            );
        } else {
            self.status = format!("Voice profile ready (match {:.2}).", consistency);
        }
        self.enrolling = false;
        self.enrollment_active = false;
        self.enrollment_result = Some(Ok(profile));
        self.after_enrollment();
    }

    fn fail_enrollment(&mut self, message: String) {
        self.enrolling = false;
        self.enrollment_active = false;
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
