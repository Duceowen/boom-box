use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ort::session::{builder::GraphOptimizationLevel, Session};
use ort::value::Tensor;
use realfft::RealFftPlanner;

use crate::voxlock::{self, Decimator, Interpolator, VoxLock, VoxLockEvent};
use crate::{db_to_lin, smooth_coeff, VoiceMode, VoiceParams, SAMPLE_RATE};

const MODEL_BYTES: u64 = 26_530_309;
const EMBEDDING_DIM: usize = 256;
const WINDOW: usize = 12_000;
/// Marks analysis ids that belong to Voice Lock rather than the basic gate.
const LOCK_ID_FLAG: u64 = 1 << 63;
/// A decision every 200 ms (16 kHz samples). Each one looks at the most recent
/// WINDOW of audio, so the held audio is 200 ms instead of the whole window.
const HOP: usize = 3_200;
const ENROLL_WINDOW: usize = 8_000;
/// Six half-second samples make the three seconds of voice that Voice Lock needs.
const ENROLL_SAMPLES: usize = 6;
/// Voice Lock checks who is talking every 100 ms (16 kHz samples).
/// Output runs this far behind (48 kHz samples, 160 ms) so a decision can reach
/// speech that was already said when the check finishes.
const LOCK_LOOKAHEAD: usize = 4_800;
const ENROLL_TIMEOUT: Duration = Duration::from_secs(45);
const MIN_CONSISTENCY: f32 = 0.20;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct EnrollmentInfo {
    pub active: bool,
    pub good: u32,
    pub rejected: u32,
    pub elapsed_ms: u32,
    pub peak: f32,
}

#[derive(Debug)]
enum Command {
    Analyze {
        id: u64,
        window: Vec<f32>,
        profile: Vec<f32>,
    },
    Enroll {
        window: Vec<f32>,
    },
}

#[derive(Debug)]
enum Response {
    Analysis {
        id: u64,
        result: Result<f32, String>,
    },
    Enrollment(Result<Option<Vec<f32>>, String>),
}

struct PendingChunk {
    id: u64,
    samples: Vec<f32>,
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
        voxlock::init_ort(runtime)?;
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

fn worker(
    model: PathBuf,
    runtime: PathBuf,
    commands: Receiver<Command>,
    responses: Sender<Response>,
    stop: Arc<AtomicBool>,
) {
    let mut speaker: Option<SpeakerModel> = None;
    let mut failure: Option<String> = None;
    let mut failed_at: Option<Instant> = None;
    while !stop.load(Ordering::Relaxed) {
        let Ok(command) = commands.recv() else {
            break;
        };
        // A missing file can appear later (an install finishing, a file copied
        // in), and this worker stays alive while Target Voice is on. Try again
        // every couple of seconds instead of remembering the first failure.
        let retry = failed_at
            .map(|at| at.elapsed() >= Duration::from_secs(2))
            .unwrap_or(true);
        if speaker.is_none() && (failure.is_none() || retry) {
            match SpeakerModel::load(&model, &runtime) {
                Ok(loaded) => {
                    speaker = Some(loaded);
                    failure = None;
                    failed_at = None;
                }
                Err(err) => {
                    failure = Some(err);
                    failed_at = Some(Instant::now());
                }
            }
        }
        if let Some(err) = failure.as_ref() {
            let message = err.clone();
            match command {
                Command::Analyze { id, .. } => {
                    let _ = responses.send(Response::Analysis {
                        id,
                        result: Err(message),
                    });
                }
                Command::Enroll { .. } => {
                    let _ = responses.send(Response::Enrollment(Err(message)));
                }
            }
            continue;
        }
        let Some(speaker) = speaker.as_mut() else {
            continue;
        };
        match command {
            Command::Analyze {
                id,
                window,
                profile,
            } => {
                let result = speaker.embed(&window).map(|embedding| {
                    // -2 means there was too little speech to judge.
                    embedding
                        .as_ref()
                        .map(|value| cosine(&profile, value))
                        .unwrap_or(-2.0)
                });
                let _ = responses.send(Response::Analysis { id, result });
            }
            Command::Enroll { window } => {
                let _ = responses.send(Response::Enrollment(speaker.embed(&window)));
            }
        }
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
    input_chunk: Vec<f32>,
    analysis_chunk: Vec<f32>,
    downsample: [f32; 3],
    downsample_count: usize,
    next_id: u64,
    hop_count: usize,
    pending: VecDeque<PendingChunk>,
    ready: VecDeque<f32>,
    gain: f32,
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
    lock_reference: Option<Vec<f32>>,
    lock: Option<VoxLock>,
    lock_ready: bool,
    lock_failed_at: Option<Instant>,
    lock_decimator: Decimator,
    lock_interpolator: Interpolator,
    lock_inflight: Arc<AtomicBool>,
    lock_open: bool,
    lock_below: u32,
    lock_closed_for: u32,
    lock_gain: f32,
    lock_out: VecDeque<f32>,
    /// Your own full-band audio, kept in step with the model's output.
    lock_dry: VecDeque<f32>,
    lock_primed: bool,
    lock_starved: u32,
    lock_starved_logged: Option<Instant>,
    enrollment_windows: VecDeque<Vec<f32>>,
    enrollment_audio: Vec<f32>,
}

impl TargetVoiceGate {
    pub fn new() -> Self {
        Self {
            enabled: false,
            threshold: 0.5,
            strength: 0.85,
            profile: None,
            model: default_model_path(),
            runtime: default_runtime_path(),
            commands: None,
            responses: None,
            thread: None,
            stop: None,
            input_chunk: Vec::with_capacity(WINDOW * 3),
            analysis_chunk: Vec::with_capacity(WINDOW),
            downsample: [0.0; 3],
            downsample_count: 0,
            next_id: 0,
            hop_count: 0,
            pending: VecDeque::with_capacity(4),
            ready: VecDeque::with_capacity(WINDOW * 3 * 2),
            gain: 1.0,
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
            lock_reference: None,
            lock: None,
            lock_ready: false,
            lock_failed_at: None,
            lock_decimator: Decimator::new(),
            lock_interpolator: Interpolator::new(),
            lock_inflight: Arc::new(AtomicBool::new(false)),
            lock_open: false,
            lock_below: 0,
            lock_closed_for: u32::MAX,
            lock_gain: db_to_lin(-35.0),
            lock_out: VecDeque::with_capacity(LOCK_LOOKAHEAD * 4),
            lock_dry: VecDeque::with_capacity(LOCK_LOOKAHEAD * 4),
            lock_primed: false,
            lock_starved: 0,
            lock_starved_logged: None,
            enrollment_windows: VecDeque::new(),
            enrollment_audio: Vec::new(),
        }
    }

    pub fn set(&mut self, params: &VoiceParams) {
        let enabled = params.mode == VoiceMode::Target;
        let threshold = params.target_threshold.clamp(0.2, 0.8);
        let strength = params.strength.clamp(0.0, 1.0);
        if enabled != self.enabled {
            self.enabled = enabled;
            self.reset_analysis();
            if !enabled {
                self.drop_lock();
            }
            if !enabled && !self.enrolling {
                self.stop_worker();
            }
        }
        self.threshold = threshold;
        self.strength = strength;
        if enabled && self.profile.is_some() {
            self.ensure_worker();
            self.ensure_lock();
            if self.status.is_empty() {
                self.status = "Target voice ready".into();
            }
        } else if enabled && !self.enrolling {
            self.status = "Enroll your voice first".into();
        }
    }

    pub fn set_profile(&mut self, profile: &[f32]) {
        // A profile is the 256 numbers of the voiceprint, optionally followed by
        // three seconds of the voice for Voice Lock.
        let reference = unpack_reference(profile);
        let voiceprint = profile.get(..EMBEDDING_DIM).unwrap_or(profile);
        let normalized = normalize(voiceprint.to_vec());
        let reference_changed = reference != self.lock_reference;
        if reference_changed {
            self.lock_reference = reference;
            self.drop_lock();
        }
        let changed = normalized != self.profile || reference_changed;
        self.profile = normalized;
        if changed {
            self.reset_analysis();
            if self.enabled && self.profile.is_some() {
                self.status = "Target voice ready".into();
                self.ensure_worker();
                self.ensure_lock();
            } else if self.enabled {
                self.status = "Enroll your voice first".into();
                if !self.enrolling {
                    self.stop_worker();
                }
            }
        }
    }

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
                output.copy_from_slice(input);
                return;
            }
            for sample in input {
                self.accept_sample(*sample, true);
            }
            self.poll_responses();
            return;
        }
        if !self.enabled || self.profile.is_none() {
            output.copy_from_slice(input);
            return;
        }
        if self.lock.is_none() && self.lock_reference.is_some() {
            self.ensure_lock();
        }
        if self.lock.is_some() && self.process_lock(input, output) {
            return;
        }
        for sample in input {
            self.accept_sample(*sample, false);
        }
        self.poll_responses();
        let count = output.len().min(self.ready.len());
        for (dst, src) in output.iter_mut().zip(self.ready.drain(..count)) {
            *dst = src;
        }
        output[count..].fill(0.0);
    }

    pub fn start_enrollment(&mut self) {
        self.reset_analysis();
        self.enrolling = true;
        self.enrollment.clear();
        self.enrollment_pending = 0;
        self.enrollment_embeddings.clear();
        self.enrollment_result = None;
        self.enrollment_windows.clear();
        self.enrollment_audio.clear();
        self.drop_lock();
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
        self.reset_analysis();
        self.status = if self.profile.is_some() {
            "Enrollment cancelled. Existing voice profile kept.".into()
        } else {
            "Enrollment cancelled.".into()
        };
        if !self.enabled {
            self.stop_worker();
        }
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
        self.commands = Some(command_tx);
        self.responses = Some(response_rx);
        self.stop = Some(stop);
    }

    fn stop_worker(&mut self) {
        self.commands.take();
        self.responses.take();
        if let Some(stop) = self.stop.take() {
            stop.store(true, Ordering::Relaxed);
        }
        self.thread.take();
    }

    fn reset_analysis(&mut self) {
        self.input_chunk.clear();
        self.analysis_chunk.clear();
        self.downsample_count = 0;
        self.hop_count = 0;
        self.next_id = self.next_id.wrapping_add(1);
        while let Some(chunk) = self.pending.pop_front() {
            self.ready.extend(chunk.samples);
        }
        self.ready.clear();
        self.gain = 1.0;
        self.lock_inflight.store(false, Ordering::Relaxed);
    }

    fn accept_sample(&mut self, sample: f32, enrolling: bool) {
        self.downsample[self.downsample_count] = sample;
        self.downsample_count += 1;
        if self.downsample_count < 3 {
            if !enrolling {
                self.input_chunk.push(sample);
            }
            return;
        }
        let value = (self.downsample[0] + self.downsample[1] + self.downsample[2]) / 3.0;
        self.downsample_count = 0;
        if enrolling {
            self.enrollment_peak = self.enrollment_peak.max(value.abs());
            self.enrollment.push(value);
            if self.enrollment.len() == ENROLL_WINDOW {
                let window = std::mem::take(&mut self.enrollment);
                let rms = (window.iter().map(|s| s * s).sum::<f32>() / window.len() as f32).sqrt();
                if rms < 0.0015 {
                    self.enrollment_rejected += 1;
                    self.status = format!(
                        "Too quiet — move closer or speak up. {} good, {} skipped.",
                        self.enrollment_good, self.enrollment_rejected
                    );
                } else if self
                    .commands
                    .as_ref()
                    .and_then(|sender| {
                        sender
                            .send(Command::Enroll {
                                window: window.clone(),
                            })
                            .ok()
                    })
                    .is_some()
                {
                    self.enrollment_windows.push_back(window);
                    self.enrollment_pending += 1;
                    let collected = self.enrollment_good + self.enrollment_pending;
                    let step = collected.min(ENROLL_SAMPLES);
                    self.status = format!(
                        "Listening… keep talking naturally ({step}/{ENROLL_SAMPLES} good)"
                    );
                } else {
                    self.enrollment_rejected += 1;
                    self.status = "Voice engine is not ready. Try again.".into();
                }
            }
        } else {
            self.input_chunk.push(sample);
            self.analysis_chunk.push(value);
            self.hop_count += 1;
            if self.analysis_chunk.len() > WINDOW {
                let extra = self.analysis_chunk.len() - WINDOW;
                self.analysis_chunk.drain(..extra);
            }
            if self.hop_count >= HOP {
                self.hop_count = 0;
                let window = self.analysis_chunk.clone();
                let samples = std::mem::take(&mut self.input_chunk);
                let id = self.next_id;
                self.next_id = self.next_id.wrapping_add(1);
                if let Some(profile) = self.profile.as_ref() {
                    if self.pending.len() < 4
                        && self
                            .commands
                            .as_ref()
                            .and_then(|sender| {
                                sender
                                    .send(Command::Analyze {
                                        id,
                                        window,
                                        profile: profile.clone(),
                                    })
                                    .ok()
                            })
                            .is_some()
                    {
                        self.pending.push_back(PendingChunk { id, samples });
                        return;
                    }
                }
                while let Some(chunk) = self.pending.pop_front() {
                    self.ready.extend(chunk.samples);
                }
                self.ready.extend(samples);
            }
        }
    }

    fn poll_responses(&mut self) {
        let Some(responses) = self.responses.take() else {
            return;
        };
        let mut disconnected = false;
        loop {
            match responses.try_recv() {
                Ok(Response::Analysis { id, result }) => {
                    if id & LOCK_ID_FLAG != 0 {
                        self.lock_inflight.store(false, Ordering::Release);
                        match result {
                            Ok(score) => self.lock_decide(score),
                            Err(err) => self.status = err,
                        }
                        continue;
                    }
                    let Some(index) = self.pending.iter().position(|chunk| chunk.id == id) else {
                        continue;
                    };
                    if index != 0 {
                        continue;
                    }
                    let mut chunk = self.pending.pop_front().unwrap();
                    match result {
                        Ok(score) => {
                            let target = target_gain(score, self.threshold, self.strength);
                            apply_gain(&mut chunk.samples, &mut self.gain, target);
                        }
                        Err(err) => {
                            self.status = err;
                            while let Some(waiting) = self.pending.pop_front() {
                                self.ready.extend(waiting.samples);
                            }
                        }
                    }
                    self.ready.extend(chunk.samples);
                }
                Ok(Response::Enrollment(result)) => {
                    self.enrollment_pending = self.enrollment_pending.saturating_sub(1);
                    match result {
                        Ok(Some(embedding)) => {
                            if let Some(window) = self.enrollment_windows.pop_front() {
                                self.enrollment_audio.extend(window);
                            }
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
                            self.enrollment_windows.pop_front();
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
                    self.status = "Speaker engine stopped".into();
                    while let Some(chunk) = self.pending.pop_front() {
                        self.ready.extend(chunk.samples);
                    }
                    break;
                }
            }
        }
        if !disconnected && self.commands.is_some() {
            self.responses = Some(responses);
        }
    }

    /// True while Voice Lock is cleaning the microphone, so the mixer can skip
    /// the older cleaners.
    pub fn lock_active(&self) -> bool {
        self.enabled && !self.enrolling && self.lock.is_some() && self.lock_ready
    }

    fn ensure_lock(&mut self) {
        if self.lock.is_some() || self.enrolling || !self.enabled {
            return;
        }
        let Some(reference) = self.lock_reference.clone() else {
            return;
        };
        if self
            .lock_failed_at
            .map(|at| at.elapsed() < Duration::from_secs(5))
            .unwrap_or(false)
        {
            return;
        }
        self.ensure_worker();
        let (Some(commands), Some(profile)) = (self.commands.clone(), self.profile.clone()) else {
            return;
        };
        let inflight = Arc::new(AtomicBool::new(false));
        self.lock_inflight = Arc::clone(&inflight);
        let mut counter = 0u64;
        // Runs on the Voice Lock thread, so the audio thread never builds windows.
        let on_window = Box::new(move |window: &[f32]| {
            if inflight.load(Ordering::Acquire) {
                return;
            }
            counter = counter.wrapping_add(1);
            inflight.store(true, Ordering::Release);
            let sent = commands.send(Command::Analyze {
                id: LOCK_ID_FLAG | counter,
                window: window.to_vec(),
                profile: profile.clone(),
            });
            if sent.is_err() {
                inflight.store(false, Ordering::Release);
            }
        });
        self.lock = Some(VoxLock::start(
            voxlock::default_dir(),
            self.runtime.clone(),
            reference,
            on_window,
        ));
        self.lock_ready = false;
        self.lock_primed = false;
        self.status = "Starting Voice Lock…".into();
    }

    fn drop_lock(&mut self) {
        self.lock = None;
        self.lock_ready = false;
        self.lock_primed = false;
        self.lock_open = false;
        self.lock_below = 0;
        self.lock_closed_for = u32::MAX;
        self.lock_out.clear();
        self.lock_dry.clear();
        self.lock_inflight.store(false, Ordering::Relaxed);
    }

    /// Voice Lock path. Returns false when it just stopped, so the caller can
    /// fall back to the basic voice gate for this block.
    fn process_lock(&mut self, input: &[f32], output: &mut [f32]) -> bool {
        loop {
            let event = self.lock.as_ref().and_then(|lock| lock.try_event());
            match event {
                Some(VoxLockEvent::Ready) => {
                    self.lock_ready = true;
                    self.status = "Voice Lock active".into();
                }
                Some(VoxLockEvent::Failed(err)) => {
                    self.status =
                        format!("Voice Lock is unavailable ({err}). Using the basic voice gate.");
                    self.lock_failed_at = Some(Instant::now());
                    self.drop_lock();
                    return false;
                }
                None => break,
            }
        }
        if !self.lock_ready {
            output.copy_from_slice(input);
            return true;
        }
        if !self.lock_primed {
            self.lock_primed = true;
            self.lock_out
                .extend(std::iter::repeat(0.0).take(LOCK_LOOKAHEAD));
        }
        if let Some(lock) = self.lock.as_mut() {
            for sample in input {
                self.lock_dry.push_back(*sample);
                if let Some(low) = self.lock_decimator.push_one(*sample) {
                    // A full ring means the engine is behind; it will skip ahead.
                    lock.send_sample(low);
                }
            }
            while let Some(sample) = lock.pop_audio() {
                // The model only decides when you are talking. What plays is your
                // own full-band audio, swapped in sample for sample.
                let before = self.lock_out.len();
                self.lock_interpolator.push(sample, &mut self.lock_out);
                let added = self.lock_out.len() - before;
                self.lock_out.truncate(before);
                for _ in 0..added {
                    let dry = self.lock_dry.pop_front().unwrap_or(0.0);
                    self.lock_out.push_back(dry);
                }
            }
            while self.lock_dry.len() > LOCK_LOOKAHEAD * 4 {
                self.lock_dry.pop_front();
            }
        }
        self.poll_responses();
        if self.lock_starved > 0
            && self
                .lock_starved_logged
                .map(|at| at.elapsed() >= Duration::from_secs(2))
                .unwrap_or(true)
        {
            log::warn!(
                "Voice Lock ran out of audio for {} samples; the engine is behind",
                self.lock_starved
            );
            self.lock_starved = 0;
            self.lock_starved_logged = Some(Instant::now());
        }
        let attack = smooth_coeff(0.010, SAMPLE_RATE);
        let release = smooth_coeff(0.120, SAMPLE_RATE);
        let target = if self.lock_open {
            1.0
        } else {
            db_to_lin(-28.0)
        };
        for out in output.iter_mut() {
            let sample = match self.lock_out.pop_front() {
                Some(sample) => sample,
                None => {
                    self.lock_starved += 1;
                    0.0
                }
            };
            let coeff = if target > self.lock_gain {
                attack
            } else {
                release
            };
            self.lock_gain += (target - self.lock_gain) * coeff;
            *out = sample * self.lock_gain;
        }
        true
    }

    /// Decide whether the cleaned audio is the enrolled voice. The gate opens on
    /// one good score and closes after three weak ones in a row (0.3 s).
    fn lock_decide(&mut self, score: f32) {
        if !self.lock_open {
            self.lock_closed_for = self.lock_closed_for.saturating_add(1);
        }
        if score <= -1.5 {
            // Too little speech to judge. Silence has nothing to let through.
            return;
        }
        // Within two seconds of closing it is most likely you again after a
        // pause, so a weaker match is enough. A stranger needs the full score.
        let recent = self.lock_closed_for <= 40;
        let open_at = if recent {
            (self.threshold * 0.3).clamp(0.10, 0.25)
        } else {
            (self.threshold * 0.4).clamp(0.12, 0.35)
        };
        let close_at = (self.threshold * 0.2).clamp(0.04, 0.18);
        if !self.lock_open {
            if score >= open_at {
                self.lock_open = true;
                self.lock_below = 0;
            }
        } else if score < close_at {
            self.lock_below += 1;
            if self.lock_below >= 10 {
                self.lock_open = false;
                self.lock_closed_for = 0;
            }
        } else {
            self.lock_below = 0;
        }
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
        // Keep three seconds of the voice with the voiceprint, as whole-number
        // samples, so Voice Lock can learn who to keep.
        let mut profile = profile;
        if self.enrollment_audio.len() >= voxlock::REFERENCE_SAMPLES {
            profile.extend(
                self.enrollment_audio[..voxlock::REFERENCE_SAMPLES]
                    .iter()
                    .map(|sample| (sample.clamp(-1.0, 1.0) * 32_767.0).round()),
            );
        }
        self.enrolling = false;
        self.enrollment_active = false;
        self.enrollment_result = Some(Ok(profile));
        if !self.enabled {
            self.stop_worker();
        }
    }

    fn fail_enrollment(&mut self, message: String) {
        self.enrolling = false;
        self.enrollment_active = false;
        self.enrollment_result = Some(Err(message.clone()));
        self.status = message;
        if !self.enabled {
            self.stop_worker();
        }
    }
}

impl Default for TargetVoiceGate {
    fn default() -> Self {
        Self::new()
    }
}

fn unpack_reference(profile: &[f32]) -> Option<Vec<f32>> {
    if profile.len() != EMBEDDING_DIM + voxlock::REFERENCE_SAMPLES
        || profile.iter().any(|value| !value.is_finite())
    {
        return None;
    }
    Some(
        profile[EMBEDDING_DIM..]
            .iter()
            .map(|value| value / 32_767.0)
            .collect(),
    )
}

fn apply_gain(samples: &mut [f32], gain: &mut f32, target: f32) {
    let attack = smooth_coeff(0.015, SAMPLE_RATE);
    let release = smooth_coeff(0.12, SAMPLE_RATE);
    for sample in samples {
        let coeff = if target > *gain { attack } else { release };
        *gain += (target - *gain) * coeff;
        *sample *= *gain;
    }
}

fn target_gain(score: f32, threshold: f32, strength: f32) -> f32 {
    if score >= threshold {
        return 1.0;
    }
    let width = 0.12;
    let blend = ((score - (threshold - width)) / width).clamp(0.0, 1.0);
    let closed = db_to_lin(-(6.0 + strength * 36.0));
    closed + (1.0 - closed) * blend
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

    #[test]
    fn target_gain_opens_at_the_threshold_and_closes_below_it() {
        assert_eq!(target_gain(0.7, 0.5, 0.85), 1.0);
        assert!(target_gain(0.38, 0.5, 0.85) < 0.2);
        assert!(target_gain(0.3, 0.5, 0.85) < target_gain(0.45, 0.5, 0.85));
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
