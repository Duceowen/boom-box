// Copyright (C) 2026 BoomBox contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Voice Lock engine: streaming target-speaker extraction.
//!
//! This runs the VoxLock model (Apache-2.0, https://huggingface.co/Hansda/VoxLock-SVD-7.49M).
//! Give it about three seconds of the person to keep and it pulls that voice
//! out of a live 16 kHz stream, turning down other people who talk over them.
//!
//! The model is an overlap separator. A different person talking alone passes
//! through it, so the voiceprint gate in `speaker.rs` makes the final call.
//!
//! The network runs on its own thread so the audio callback never waits for it.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};

use ort::session::Session;
use rtrb::{Consumer, Producer, RingBuffer};
use ort::value::{Tensor, TensorRef};

/// Samples of reference voice the model takes (3 s at 16 kHz).
pub const REFERENCE_SAMPLES: usize = 48_000;
const HOP: usize = 128;
const NFFT: usize = 512;
const PAD: usize = 256;
/// The network returns the voice at about -2x. This restores the input level.
const GAIN: f32 = -0.5;
const FRAMES_PER_RUN: usize = 100;
/// If the worker falls this far behind (16 kHz samples), it skips ahead.
const MAX_BACKLOG: usize = 16_000;
/// Ring buffer size between the audio thread and the engine thread (1 s at 16 kHz).
const RING: usize = 16_000;
/// Window handed to the voiceprint check (16 kHz samples) and how often.
const WINDOW_SAMPLES: usize = 12_000;
const WINDOW_HOP: usize = 1_600;
const STATE_LEN: usize = 3 * 32 * 256;

/// Load ONNX Runtime once for every model in this process.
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

pub(crate) fn default_dir() -> PathBuf {
    if let Some(path) = std::env::var_os("BOOMBOX_VOXLOCK_DIR") {
        return PathBuf::from(path);
    }
    std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("models")
        .join("voxlock")
}

fn window() -> &'static [f32; NFFT] {
    static WINDOW: OnceLock<[f32; NFFT]> = OnceLock::new();
    WINDOW.get_or_init(|| {
        std::array::from_fn(|n| {
            let hann = 0.5 - 0.5 * (std::f64::consts::TAU * n as f64 / NFFT as f64).cos();
            (hann * hann) as f32
        })
    })
}

struct Stream {
    enroll_n: Vec<f32>,
    k: Vec<f32>,
    v: Vec<f32>,
    h: Vec<f32>,
    c: Vec<f32>,
    head: Vec<f32>,
    buf: Option<Vec<f32>>,
    ola: Vec<f32>,
    env: Vec<f32>,
    dropped: usize,
}

impl Stream {
    fn new(enroll: &mut Session, reference: &[f32]) -> Result<Self, String> {
        let mut sample = reference.to_vec();
        sample.resize(REFERENCE_SAMPLES, 0.0);
        let input = Tensor::from_array(([1_i64, REFERENCE_SAMPLES as i64], sample))
            .map_err(|err| format!("Voice Lock input failed: {err}"))?;
        let mut outputs = enroll
            .run(ort::inputs!["enroll" => input])
            .map_err(|err| format!("Voice Lock enrollment failed: {err}"))?;
        let mut take = |name: &str| -> Result<Vec<f32>, String> {
            let value = outputs
                .remove(name)
                .ok_or_else(|| format!("Voice Lock model has no output {name}"))?;
            let (_shape, data) = value
                .try_extract_tensor::<f32>()
                .map_err(|err| format!("Voice Lock output failed: {err}"))?;
            Ok(data.to_vec())
        };
        let enroll_n = take("enroll_n")?;
        let k = take("k")?;
        let v = take("v")?;
        Ok(Self {
            enroll_n,
            k,
            v,
            h: vec![0.0; STATE_LEN],
            c: vec![0.0; STATE_LEN],
            head: Vec::new(),
            buf: None,
            ola: vec![0.0; NFFT],
            env: vec![0.0; NFFT],
            dropped: 0,
        })
    }

    /// Fresh padding and overlap-add state. The voice and the memory stay.
    fn restart(&mut self) {
        self.head.clear();
        self.buf = None;
        self.ola = vec![0.0; NFFT];
        self.env = vec![0.0; NFFT];
        self.dropped = 0;
    }

    fn push(&mut self, chunk: &mut Session, input: &[f32]) -> Result<Vec<f32>, String> {
        match self.buf.as_mut() {
            None => {
                self.head.extend_from_slice(input);
                if self.head.len() <= PAD {
                    return Ok(Vec::new());
                }
                // Reflect padding, the same as the model's STFT centering.
                let mut buf: Vec<f32> = self.head[1..=PAD].iter().rev().copied().collect();
                buf.extend_from_slice(&self.head);
                self.buf = Some(buf);
                self.head.clear();
                self.dropped = PAD;
            }
            Some(buf) => buf.extend_from_slice(input),
        }
        let win = window();
        let mut out = Vec::new();
        loop {
            let Some(buf) = self.buf.as_mut() else { break };
            if buf.len() < NFFT {
                break;
            }
            let frames = FRAMES_PER_RUN.min(1 + (buf.len() - NFFT) / HOP);
            let used = (frames - 1) * HOP + NFFT;
            let wav = TensorRef::from_array_view(([1_i64, used as i64], &buf[..used]))
                .map_err(|err| format!("Voice Lock input failed: {err}"))?;
            let enroll_n = TensorRef::from_array_view(([257_i64, 376], &self.enroll_n[..]))
                .map_err(|err| format!("Voice Lock input failed: {err}"))?;
            let k = TensorRef::from_array_view(([32_i64, 2, 64, 298], &self.k[..]))
                .map_err(|err| format!("Voice Lock input failed: {err}"))?;
            let v = TensorRef::from_array_view(([32_i64, 2, 298, 64], &self.v[..]))
                .map_err(|err| format!("Voice Lock input failed: {err}"))?;
            let h = TensorRef::from_array_view(([3_i64, 32, 256], &self.h[..]))
                .map_err(|err| format!("Voice Lock input failed: {err}"))?;
            let c = TensorRef::from_array_view(([3_i64, 32, 256], &self.c[..]))
                .map_err(|err| format!("Voice Lock input failed: {err}"))?;
            let mut outputs = chunk
                .run(ort::inputs![
                    "wav" => wav,
                    "enroll_n" => enroll_n,
                    "k" => k,
                    "v" => v,
                    "h" => h,
                    "c" => c,
                ])
                .map_err(|err| format!("Voice Lock failed: {err}"))?;
            let fetch = |outputs: &mut ort::session::SessionOutputs, name: &str| -> Result<Vec<f32>, String> {
                let value = outputs
                    .remove(name)
                    .ok_or_else(|| format!("Voice Lock model has no output {name}"))?;
                let (_shape, data) = value
                    .try_extract_tensor::<f32>()
                    .map_err(|err| format!("Voice Lock output failed: {err}"))?;
                Ok(data.to_vec())
            };
            let result = fetch(&mut outputs, "frames")?;
            let next_h = fetch(&mut outputs, "h_out")?;
            let next_c = fetch(&mut outputs, "c_out")?;
            drop(outputs);
            if next_h.len() != STATE_LEN || next_c.len() != STATE_LEN || result.len() < frames * NFFT {
                return Err("Voice Lock returned an unexpected shape".into());
            }
            self.h = next_h;
            self.c = next_c;

            let mut ola = std::mem::take(&mut self.ola);
            let mut env = std::mem::take(&mut self.env);
            ola.resize(NFFT + frames * HOP, 0.0);
            env.resize(NFFT + frames * HOP, 0.0);
            for j in 0..frames {
                let frame = &result[j * NFFT..(j + 1) * NFFT];
                for n in 0..NFFT {
                    ola[j * HOP + n] += frame[n];
                    env[j * HOP + n] += win[n];
                }
            }
            let done = frames * HOP;
            let cut = self.dropped.min(done);
            self.dropped -= cut;
            for n in cut..done {
                let weight = if env[n] > 1.0e-11 { env[n] } else { 1.0 };
                out.push(ola[n] / weight * GAIN);
            }
            self.ola = ola.split_off(done);
            self.env = env.split_off(done);
            if let Some(buf) = self.buf.as_mut() {
                buf.drain(..done);
            }
        }
        Ok(out)
    }
}

pub(crate) enum VoxLockEvent {
    Ready,
    Failed(String),
}

/// Called on the engine thread with the latest cleaned window, about every 100 ms.
pub(crate) type WindowCallback = Box<dyn FnMut(&[f32]) + Send>;

/// A running Voice Lock engine on its own thread.
///
/// The audio thread only pushes and pops samples through two lock-free ring
/// buffers. It never allocates, locks, or waits on the model.
pub(crate) struct VoxLock {
    input: Producer<f32>,
    output: Consumer<f32>,
    events: Receiver<VoxLockEvent>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl VoxLock {
    pub(crate) fn start(
        dir: PathBuf,
        runtime: PathBuf,
        reference: Vec<f32>,
        on_window: WindowCallback,
    ) -> Self {
        let (input_tx, input_rx) = RingBuffer::<f32>::new(RING);
        let (output_tx, output_rx) = RingBuffer::<f32>::new(RING);
        let (event_tx, event_rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let thread = thread::Builder::new()
            .name("boombox-voicelock".into())
            .spawn(move || {
                worker(
                    dir,
                    runtime,
                    reference,
                    input_rx,
                    output_tx,
                    event_tx,
                    on_window,
                    thread_stop,
                )
            })
            .ok();
        Self {
            input: input_tx,
            output: output_rx,
            events: event_rx,
            stop,
            thread,
        }
    }

    /// Queue one 16 kHz sample. Returns false if the engine is too far behind.
    pub(crate) fn send_sample(&mut self, sample: f32) -> bool {
        self.input.push(sample).is_ok()
    }

    /// Next cleaned 16 kHz sample, if one is ready.
    pub(crate) fn pop_audio(&mut self) -> Option<f32> {
        self.output.pop().ok()
    }

    pub(crate) fn try_event(&self) -> Option<VoxLockEvent> {
        match self.events.try_recv() {
            Ok(event) => Some(event),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                if self.stop.load(Ordering::Relaxed) {
                    None
                } else {
                    Some(VoxLockEvent::Failed("Voice Lock engine stopped".into()))
                }
            }
        }
    }
}

impl Drop for VoxLock {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // The worker leaves on its own. Joining here could stall the audio thread.
        self.thread.take();
    }
}

#[allow(clippy::too_many_arguments)]
fn worker(
    dir: PathBuf,
    runtime: PathBuf,
    reference: Vec<f32>,
    mut input: Consumer<f32>,
    mut output: Producer<f32>,
    events: mpsc::Sender<VoxLockEvent>,
    mut on_window: WindowCallback,
    stop: Arc<AtomicBool>,
) {
    let loaded = load(&dir, &runtime);
    let (mut enroll, mut chunk) = match loaded {
        Ok(sessions) => sessions,
        Err(err) => {
            let _ = events.send(VoxLockEvent::Failed(err));
            return;
        }
    };
    let mut stream = match Stream::new(&mut enroll, &reference) {
        Ok(stream) => stream,
        Err(err) => {
            let _ = events.send(VoxLockEvent::Failed(err));
            return;
        }
    };
    drop(enroll);
    let _ = events.send(VoxLockEvent::Ready);
    let mut audio: Vec<f32> = Vec::with_capacity(RING);
    let mut window: Vec<f32> = Vec::with_capacity(WINDOW_SAMPLES + WINDOW_HOP);
    let mut since_window = 0usize;
    while !stop.load(Ordering::Relaxed) {
        audio.clear();
        let available = input.slots();
        for _ in 0..available {
            match input.pop() {
                Ok(sample) => audio.push(sample),
                Err(_) => break,
            }
        }
        if audio.is_empty() {
            if input.is_abandoned() {
                break;
            }
            thread::sleep(std::time::Duration::from_millis(2));
            continue;
        }
        if audio.len() > MAX_BACKLOG {
            // Far behind. Keep the newest audio and start a clean segment.
            log::warn!("Voice Lock fell behind by {} samples; skipping ahead", audio.len());
            audio.drain(..audio.len() - 3_200);
            stream.restart();
        }
        match stream.push(&mut chunk, &audio) {
            Ok(out) => {
                for sample in &out {
                    // A full ring means the audio thread stopped listening. Drop it.
                    let _ = output.push(*sample);
                }
                window.extend_from_slice(&out);
                if window.len() > WINDOW_SAMPLES {
                    let extra = window.len() - WINDOW_SAMPLES;
                    window.drain(..extra);
                }
                since_window += out.len();
                if since_window >= WINDOW_HOP {
                    since_window = 0;
                    on_window(&window);
                }
            }
            Err(err) => {
                let _ = events.send(VoxLockEvent::Failed(err));
                break;
            }
        }
    }
}

fn load(dir: &Path, runtime: &Path) -> Result<(Session, Session), String> {
    init_ort(runtime)?;
    let build = |file: &str| -> Result<Session, String> {
        let path = dir.join(file);
        if !path.is_file() {
            return Err(format!("Voice Lock model is missing: {}", path.display()));
        }
        Session::builder()
            .and_then(|builder| builder.with_intra_threads(1)?.commit_from_file(&path))
            .map_err(|err| format!("could not load {file}: {err}"))
    };
    Ok((build("enroll.onnx")?, build("chunk_int8.onnx")?))
}

const FIR_TAPS: usize = 48;

fn taps() -> &'static [f32; FIR_TAPS] {
    static TAPS: OnceLock<[f32; FIR_TAPS]> = OnceLock::new();
    TAPS.get_or_init(|| {
        // Low pass at 7 kHz for 48 kHz audio, windowed sinc, DC gain 1.
        let cutoff = 7_000.0 / 48_000.0;
        let center = (FIR_TAPS as f64 - 1.0) / 2.0;
        let mut taps = [0.0_f64; FIR_TAPS];
        for (i, tap) in taps.iter_mut().enumerate() {
            let x = i as f64 - center;
            let arg = std::f64::consts::TAU * cutoff * x;
            let sinc = if x.abs() < 1.0e-9 { 1.0 } else { arg.sin() / arg };
            let phase = std::f64::consts::TAU * i as f64 / (FIR_TAPS as f64 - 1.0);
            let blackman = 0.42 - 0.5 * phase.cos() + 0.08 * (2.0 * phase).cos();
            *tap = 2.0 * cutoff * sinc * blackman;
        }
        let sum: f64 = taps.iter().sum();
        std::array::from_fn(|i| (taps[i] / sum) as f32)
    })
}

/// 48 kHz to 16 kHz.
pub(crate) struct Decimator {
    history: [f32; FIR_TAPS],
    at: usize,
    phase: usize,
}

impl Decimator {
    pub(crate) fn new() -> Self {
        Self {
            history: [0.0; FIR_TAPS],
            at: 0,
            phase: 0,
        }
    }

    /// Feed one 48 kHz sample. Every third call returns a 16 kHz sample.
    pub(crate) fn push_one(&mut self, sample: f32) -> Option<f32> {
        self.history[self.at] = sample;
        self.phase += 1;
        let mut result = None;
        if self.phase == 3 {
            self.phase = 0;
            let taps = taps();
            let mut sum = 0.0;
            for (i, tap) in taps.iter().enumerate() {
                sum += tap * self.history[(self.at + FIR_TAPS - i) % FIR_TAPS];
            }
            result = Some(sum);
        }
        self.at = (self.at + 1) % FIR_TAPS;
        result
    }

    #[cfg(test)]
    pub(crate) fn push(&mut self, sample: f32, out: &mut Vec<f32>) {
        if let Some(value) = self.push_one(sample) {
            out.push(value);
        }
    }
}

/// 16 kHz to 48 kHz.
pub(crate) struct Interpolator {
    history: [f32; FIR_TAPS / 3],
    at: usize,
}

impl Interpolator {
    pub(crate) fn new() -> Self {
        Self {
            history: [0.0; FIR_TAPS / 3],
            at: 0,
        }
    }

    pub(crate) fn push(&mut self, sample: f32, out: &mut impl Extend<f32>) {
        let size = FIR_TAPS / 3;
        self.history[self.at] = sample;
        let taps = taps();
        let mut frame = [0.0_f32; 3];
        for (phase, value) in frame.iter_mut().enumerate() {
            let mut sum = 0.0;
            for k in 0..size {
                sum += taps[3 * k + phase] * self.history[(self.at + size - k) % size];
            }
            *value = 3.0 * sum;
        }
        out.extend(frame);
        self.at = (self.at + 1) % size;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resamplers_keep_a_voice_band_tone() {
        let mut down = Decimator::new();
        let mut up = Interpolator::new();
        let tone: Vec<f32> = (0..48_000)
            .map(|i| 0.5 * (std::f32::consts::TAU * 1_000.0 * i as f32 / 48_000.0).sin())
            .collect();
        let mut low = Vec::new();
        for s in &tone {
            down.push(*s, &mut low);
        }
        let mut back: Vec<f32> = Vec::new();
        for s in &low {
            up.push(*s, &mut back);
        }
        assert!((low.len() as i64 - 16_000).abs() <= 1);
        let rms = |x: &[f32]| (x.iter().map(|v| v * v).sum::<f32>() / x.len() as f32).sqrt();
        let ratio = rms(&back[24_000..40_000]) / rms(&tone[24_000..40_000]);
        assert!((ratio - 1.0).abs() < 0.05, "round trip level {ratio}");
    }

    fn read_f32(path: &str) -> Vec<f32> {
        std::fs::read(path)
            .unwrap()
            .chunks_exact(4)
            .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            .collect()
    }

    fn sisdr(estimate: &[f32], reference: &[f32]) -> f32 {
        let n = estimate.len().min(reference.len());
        let (e, r) = (&estimate[..n], &reference[..n]);
        let scale = e.iter().zip(r).map(|(a, b)| a * b).sum::<f32>()
            / r.iter().map(|b| b * b).sum::<f32>().max(1.0e-9);
        let target: Vec<f32> = r.iter().map(|b| b * scale).collect();
        let signal = target.iter().map(|v| v * v).sum::<f32>();
        let noise = e.iter().zip(&target).map(|(a, b)| (a - b) * (a - b)).sum::<f32>();
        10.0 * (signal / noise.max(1.0e-9)).log10()
    }

    /// Needs the model files and example audio. Set BOOMBOX_VOXLOCK_TEST to the
    /// folder holding mix.f32, ref.f32 and cl.f32, plus ORT_DYLIB_PATH.
    #[test]
    fn extraction_improves_an_overlapped_clip() {
        let Some(data) = std::env::var_os("BOOMBOX_VOXLOCK_TEST") else {
            return;
        };
        let data = PathBuf::from(data);
        let mix = read_f32(data.join("mix.f32").to_str().unwrap());
        let reference = read_f32(data.join("ref.f32").to_str().unwrap());
        let clean = read_f32(data.join("cl.f32").to_str().unwrap());
        let runtime = PathBuf::from(std::env::var_os("ORT_DYLIB_PATH").unwrap());
        let mut engine = VoxLock::start(default_dir(), runtime, reference, Box::new(|_| {}));
        let mut out = Vec::new();
        let mut ready = false;
        let started = std::time::Instant::now();
        let mut sent = 0;
        while started.elapsed().as_secs() < 60 {
            while let Some(event) = engine.try_event() {
                match event {
                    VoxLockEvent::Ready => ready = true,
                    VoxLockEvent::Failed(err) => panic!("{err}"),
                }
            }
            while let Some(sample) = engine.pop_audio() {
                out.push(sample);
            }
            if ready && sent < mix.len() {
                let end = (sent + 320).min(mix.len());
                for sample in &mix[sent..end] {
                    assert!(engine.send_sample(*sample));
                }
                sent = end;
                // Real time: 20 ms of audio every 20 ms.
                std::thread::sleep(std::time::Duration::from_millis(18));
            }
            if sent == mix.len() && out.len() + 400 >= mix.len() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        eprintln!("done in {:?} out {}", started.elapsed(), out.len());
        assert!(out.len() + 400 >= mix.len(), "only {} of {}", out.len(), mix.len());
        let input_score = sisdr(&mix, &clean);
        let output_score = sisdr(&out, &clean);
        eprintln!("SI-SDR input {input_score:.2} output {output_score:.2}");
        assert!(output_score > input_score + 4.0);
    }
    /// Whole chain: enroll, then a pause test. Needs BOOMBOX_VOXLOCK_TEST
    /// (mix.f32 ref.f32 seq.f32), BOOMBOX_SPEAKER_MODEL and ORT_DYLIB_PATH.
    #[test]
    fn voice_lock_passes_the_owner_and_mutes_someone_else() {
        use crate::{TargetVoiceGate, VoiceMode, VoiceParams};
        let Some(data) = std::env::var_os("BOOMBOX_VOXLOCK_TEST") else {
            return;
        };
        let data = PathBuf::from(data);
        let reference = read_f32(data.join("ref.f32").to_str().unwrap());
        let seq = read_f32(data.join("seq.f32").to_str().unwrap());
        let up = |x: &[f32]| -> Vec<f32> { x.iter().flat_map(|s| [*s, *s, *s]).collect() };
        let params = VoiceParams {
            mode: VoiceMode::Target,
            ..VoiceParams::default()
        };
        let mut gate = TargetVoiceGate::new();
        gate.start_enrollment();
        let enroll_audio = up(&reference);
        let mut profile = None;
        let started = std::time::Instant::now();
        'enroll: while started.elapsed().as_secs() < 90 {
            for block in enroll_audio.chunks(480) {
                let mut out = vec![0.0; block.len()];
                gate.process(block, &mut out);
                std::thread::sleep(std::time::Duration::from_millis(4));
                if let Some(result) = gate.take_enrollment() {
                    profile = Some(result.expect("enrollment failed"));
                    break 'enroll;
                }
            }
        }
        let profile = profile.expect("enrollment did not finish");
        assert_eq!(profile.len(), 256 + REFERENCE_SAMPLES, "profile should carry the voice");
        gate.set_profile(&profile);
        gate.set(&params);
        let input = up(&seq);
        let mut output = Vec::new();
        for block in input.chunks(480) {
            let mut out = vec![0.0; block.len()];
            gate.set(&params);
            gate.process(block, &mut out);
            output.extend(out);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        eprintln!("status: {}  active: {}", gate.status(), gate.lock_active());
        let rms = |x: &[f32]| (x.iter().map(|v| v * v).sum::<f32>() / x.len().max(1) as f32).sqrt();
        let db = |x: f32| 20.0 * x.max(1.0e-9).log10();
        let sr = 48_000;
        // The chain runs about a quarter of a second behind.
        let delay = sr / 4;
        let seg = |a: f32, b: f32| (a * sr as f32) as usize..(b * sr as f32) as usize;
        let owner = db(rms(&output[delay + seg(0.5, 3.0).start..delay + seg(0.5, 3.0).end]));
        let other = db(rms(&output[delay + seg(4.0, 6.0).start..delay + seg(4.0, 6.0).end]));
        let owner_in = db(rms(&input[seg(0.5, 3.0)]));
        let other_in = db(rms(&input[seg(4.0, 6.0)]));
        let back = db(rms(&output[delay + seg(6.8, 8.0).start..(delay + seg(6.8, 8.0).end).min(output.len())]));
        eprintln!("owner {owner_in:.1} -> {owner:.1} dB, other {other_in:.1} -> {other:.1} dB, owner again -> {back:.1} dB");
        assert!(gate.lock_active(), "Voice Lock did not start: {}", gate.status());
        assert!(owner > owner_in - 4.0, "owner was cut");
        assert!(other < other_in - 15.0, "someone else got through");
        assert!(back > owner_in - 8.0, "owner was cut after the pause");
    }
}
