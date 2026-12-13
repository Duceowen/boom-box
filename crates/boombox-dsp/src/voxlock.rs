// Copyright (C) 2026 BoomBox contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Voice Lock: a side-chain check of who is talking, for My voice.
//!
//! VoxLock (Apache-2.0, see THIRD_PARTY.md) is a target-speaker extraction
//! model: given three seconds of your voice, it keeps that voice in a 16 kHz
//! stream and turns other voices down. Here its audio is never heard. A 16 kHz
//! copy of the microphone runs through it on its own thread, and every 10 ms
//! the worker compares how much came out with how much went in. Your voice
//! comes through whole (about 0 dB); someone else comes out several dB down.
//! That ratio is the "this is you" confidence that sets the gate on the
//! full-band 48 kHz voice in `speaker.rs`.
//!
//! The audio thread only pushes samples into a lock-free ring and reads two
//! atomics. If the model falls behind, nothing waits: the gate sees that the
//! confidence is stale and uses the voiceprint check instead.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use ort::session::Session;
use ort::value::{Tensor, TensorRef};
use rtrb::{Consumer, Producer, RingBuffer};

/// Samples of reference voice the model takes (3 s at 16 kHz).
pub const REFERENCE_SAMPLES: usize = 48_000;
const HOP: usize = 128;
const NFFT: usize = 512;
const PAD: usize = 256;
/// The network returns the voice at about -2x. This restores the input level.
const GAIN: f32 = -0.5;
const FRAMES_PER_RUN: usize = 100;
const STATE_LEN: usize = 3 * 32 * 256;
/// Audio handed to the model per run (16 kHz samples: 40 ms). Measured on a
/// desktop CPU, 20 ms runs cost about 19% of one core, 40 ms 14%, 80 ms 12%;
/// larger runs also make each decision later.
const CHUNK: usize = 640;
/// One confidence frame: 10 ms at 16 kHz.
pub(crate) const FRAME: usize = 160;
/// Frames summed for each confidence value (30 ms).
const WINDOW_FRAMES: usize = 3;
/// Ring between the audio thread and the worker (1 s).
const RING: usize = 16_000;
/// With this much unprocessed audio (0.5 s) the worker drops the old part and
/// starts a clean segment.
const MAX_BACKLOG: usize = 8_000;
/// Kept-to-input ratios (dB) that count as fully you and fully someone else.
/// Tuned on two synthetic voices: the enrolled one stayed within 0.4 dB, the
/// other sat mostly 5 to 15 dB down.
const OPEN_DB: f32 = -1.0;
const CLOSED_DB: f32 = -3.0;
/// Mean square below which a window is too quiet to judge (-60 dBFS).
const QUIET: f32 = 1.0e-6;

const LOADING: u8 = 0;
const RUNNING: u8 = 1;
const FAILED: u8 = 2;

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

/// "This is you" from 0 to 1 for a window, or NaN when it is too quiet to judge.
pub(crate) fn confidence(input: f32, output: f32, samples: usize) -> f32 {
    if samples == 0 || input / (samples as f32) < QUIET {
        return f32::NAN;
    }
    let ratio = 10.0 * (output.max(1.0e-12) / input).log10();
    ((ratio - CLOSED_DB) / (OPEN_DB - CLOSED_DB)).clamp(0.0, 1.0)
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LockState {
    Loading,
    Running,
    Failed,
}

struct Shared {
    /// 16 kHz input samples the confidence below covers.
    processed: AtomicU64,
    /// Latest confidence as f32 bits; NaN while too quiet to judge.
    confidence: AtomicU32,
    state: AtomicU8,
}

/// A running Voice Lock detector. Dropping it stops the worker.
pub(crate) struct VoiceLock {
    input: Producer<f32>,
    shared: Arc<Shared>,
    stop: Arc<AtomicBool>,
    pushed: u64,
}

impl VoiceLock {
    pub(crate) fn start(dir: PathBuf, runtime: PathBuf, reference: Vec<f32>) -> Self {
        let (input, consumer) = RingBuffer::<f32>::new(RING);
        let shared = Arc::new(Shared {
            processed: AtomicU64::new(0),
            confidence: AtomicU32::new(f32::NAN.to_bits()),
            state: AtomicU8::new(LOADING),
        });
        let stop = Arc::new(AtomicBool::new(false));
        let (worker_shared, worker_stop) = (Arc::clone(&shared), Arc::clone(&stop));
        let spawned = thread::Builder::new()
            .name("boombox-voicelock".into())
            .spawn(move || worker(dir, runtime, reference, consumer, worker_shared, worker_stop));
        if let Err(err) = spawned {
            log::warn!("could not start Voice Lock: {err}");
            shared.state.store(FAILED, Ordering::Release);
        }
        Self {
            input,
            shared,
            stop,
            pushed: 0,
        }
    }

    /// Queue one 16 kHz sample. A full ring drops it; the gate then sees the
    /// detector as stale.
    pub(crate) fn push(&mut self, sample: f32) {
        if self.input.push(sample).is_ok() {
            self.pushed += 1;
        }
    }

    pub(crate) fn pushed(&self) -> u64 {
        self.pushed
    }

    pub(crate) fn processed(&self) -> u64 {
        self.shared.processed.load(Ordering::Acquire)
    }

    /// Queued 16 kHz samples the latest confidence does not cover yet.
    pub(crate) fn lag(&self) -> u64 {
        self.pushed.saturating_sub(self.processed())
    }

    pub(crate) fn confidence(&self) -> Option<f32> {
        let value = f32::from_bits(self.shared.confidence.load(Ordering::Relaxed));
        (!value.is_nan()).then_some(value)
    }

    pub(crate) fn state(&self) -> LockState {
        match self.shared.state.load(Ordering::Acquire) {
            RUNNING => LockState::Running,
            FAILED => LockState::Failed,
            _ => LockState::Loading,
        }
    }
}

impl Drop for VoiceLock {
    fn drop(&mut self) {
        // The worker leaves on its own. Joining here could stall the audio thread.
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn worker(
    dir: PathBuf,
    runtime: PathBuf,
    reference: Vec<f32>,
    mut input: Consumer<f32>,
    shared: Arc<Shared>,
    stop: Arc<AtomicBool>,
) {
    let fail = |message: String| {
        log::warn!("Voice Lock: {message}");
        shared.state.store(FAILED, Ordering::Release);
    };
    let (mut enroll, mut chunk) = match load(&dir, &runtime) {
        Ok(sessions) => sessions,
        Err(err) => return fail(err),
    };
    let mut stream = match Stream::new(&mut enroll, &reference) {
        Ok(stream) => stream,
        Err(err) => return fail(err),
    };
    drop(enroll);
    shared.state.store(RUNNING, Ordering::Release);
    log::info!("Voice Lock detector running");

    let mut fresh: Vec<f32> = Vec::with_capacity(RING);
    // Input whose model output has not come back yet, oldest first.
    let mut waiting: VecDeque<f32> = VecDeque::with_capacity(RING);
    let mut frames: VecDeque<(f32, f32)> = VecDeque::with_capacity(WINDOW_FRAMES);
    let (mut frame_in, mut frame_out, mut frame_len) = (0.0f32, 0.0f32, 0usize);
    let mut decided: u64 = 0;
    let mut busy = Duration::ZERO;
    let mut audio: usize = 0;
    let mut report_at = Instant::now() + Duration::from_secs(20);
    let mut last_skip_log: Option<Instant> = None;
    while !stop.load(Ordering::Relaxed) {
        while let Ok(sample) = input.pop() {
            fresh.push(sample);
        }
        if fresh.len() > MAX_BACKLOG {
            // Far behind. Keep the newest audio and start a clean segment.
            let dropped = fresh.len() - CHUNK;
            let abandoned = dropped + waiting.len();
            fresh.drain(..dropped);
            waiting.clear();
            frames.clear();
            (frame_in, frame_out, frame_len) = (0.0, 0.0, 0);
            stream.restart();
            decided += abandoned as u64;
            shared.confidence.store(f32::NAN.to_bits(), Ordering::Relaxed);
            shared.processed.store(decided, Ordering::Release);
            if last_skip_log.map_or(true, |at| at.elapsed() >= Duration::from_secs(60)) {
                last_skip_log = Some(Instant::now());
                log::warn!(
                    "Voice Lock detector fell {} ms behind and skipped ahead; My voice used the voiceprint check meanwhile",
                    abandoned / 16
                );
            }
        }
        if fresh.len() < CHUNK {
            if input.is_abandoned() {
                break;
            }
            thread::sleep(Duration::from_millis(4));
            continue;
        }
        let started = Instant::now();
        let out = match stream.push(&mut chunk, &fresh) {
            Ok(out) => out,
            Err(err) => return fail(err),
        };
        busy += started.elapsed();
        audio += fresh.len();
        waiting.extend(fresh.drain(..));
        // The model's output lines up sample for sample with its input.
        for value in out {
            let Some(original) = waiting.pop_front() else {
                break;
            };
            frame_in += original * original;
            frame_out += value * value;
            frame_len += 1;
            if frame_len == FRAME {
                if frames.len() == WINDOW_FRAMES {
                    frames.pop_front();
                }
                frames.push_back((frame_in, frame_out));
                (frame_in, frame_out, frame_len) = (0.0, 0.0, 0);
                let (sum_in, sum_out) = frames
                    .iter()
                    .fold((0.0, 0.0), |(a, b), (i, o)| (a + i, b + o));
                let value = confidence(sum_in, sum_out, frames.len() * FRAME);
                shared.confidence.store(value.to_bits(), Ordering::Relaxed);
                decided += FRAME as u64;
                shared.processed.store(decided, Ordering::Release);
            }
        }
        if Instant::now() >= report_at && audio > 0 {
            let seconds = audio as f32 / 16_000.0;
            log::info!(
                "Voice Lock detector: {:.0}% of one core over the last {:.0} s",
                100.0 * busy.as_secs_f32() / seconds,
                seconds
            );
            busy = Duration::ZERO;
            audio = 0;
            report_at = Instant::now() + Duration::from_secs(600);
        }
    }
}
fn load(dir: &Path, runtime: &Path) -> Result<(Session, Session), String> {
    crate::speaker::init_ort(runtime)?;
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

/// 48 kHz to 16 kHz for the models. Only the side chain uses it.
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

    pub(crate) fn reset(&mut self) {
        *self = Self::new();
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decimator_keeps_a_voice_band_tone_and_drops_a_high_one() {
        let rms = |x: &[f32]| (x.iter().map(|v| v * v).sum::<f32>() / x.len() as f32).sqrt();
        for (hz, keep) in [(1_000.0, true), (12_000.0, false)] {
            let mut down = Decimator::new();
            let mut low = Vec::new();
            for i in 0..48_000 {
                down.push(0.5 * (std::f32::consts::TAU * hz * i as f32 / 48_000.0).sin(), &mut low);
            }
            assert_eq!(low.len(), 16_000);
            let level = rms(&low[2_000..]) / (0.5 / 2f32.sqrt());
            if keep {
                assert!((level - 1.0).abs() < 0.05, "{hz} Hz kept at {level}");
            } else {
                assert!(level < 0.05, "{hz} Hz leaked at {level}");
            }
        }
    }

    #[test]
    fn confidence_maps_the_kept_ratio() {
        assert!(confidence(0.0, 0.0, 800).is_nan(), "silence is not judged");
        assert_eq!(confidence(1.0, 1.0, 800), 1.0, "all kept is you");
        assert_eq!(confidence(1.0, 0.1, 800), 0.0, "10 dB down is someone else");
        let half = confidence(1.0, 10f32.powf(-0.2), 800);
        assert!((half - 0.5).abs() < 1.0e-3, "-2 dB is halfway, got {half}");
    }
    fn read_wav_16k(path: &std::path::Path) -> Vec<f32> {
        let bytes = std::fs::read(path).unwrap();
        let mut down = Decimator::new();
        let mut out = Vec::new();
        for pair in bytes[44..].chunks_exact(2) {
            down.push(f32::from(i16::from_le_bytes([pair[0], pair[1]])) / 32768.0, &mut out);
        }
        out
    }

    /// The loudest three seconds of a clip, as VoxLock's reference.
    fn loudest_reference(clip: &[f32]) -> Vec<f32> {
        let mut best = (0, 0.0f32);
        for start in (0..clip.len().saturating_sub(REFERENCE_SAMPLES)).step_by(1_600) {
            let energy: f32 = clip[start..start + REFERENCE_SAMPLES].iter().map(|s| s * s).sum();
            if energy > best.1 {
                best = (start, energy);
            }
        }
        clip[best.0..(best.0 + REFERENCE_SAMPLES).min(clip.len())].to_vec()
    }

    /// Experiment, not a regular test: does VoxLock's output-to-input energy
    /// ratio tell the enrolled voice from someone else talking alone, and from
    /// both at once? And how much CPU does it take at different chunk sizes?
    /// Needs BOOMBOX_VLTEST (enroll-a.wav, a.wav, b.wav: 48 kHz 16-bit mono),
    /// BOOMBOX_VOXLOCK_DIR and ORT_DYLIB_PATH.
    #[test]
    #[ignore]
    fn energy_ratio_experiment() {
        let data = PathBuf::from(std::env::var_os("BOOMBOX_VLTEST").expect("BOOMBOX_VLTEST"));
        let runtime = PathBuf::from(std::env::var_os("ORT_DYLIB_PATH").expect("ORT_DYLIB_PATH"));
        let enroll_clip = read_wav_16k(&data.join("enroll-a.wav"));
        let a = read_wav_16k(&data.join("a.wav"));
        let b = read_wav_16k(&data.join("b.wav"));
        let reference = loudest_reference(&enroll_clip);
        let len = a.len().min(b.len()).min(6 * 16_000);
        let silence = vec![0.0f32; 16_000];
        // [A alone][quiet][B alone][quiet][A + B][quiet][A alone again]
        let mut scene = Vec::new();
        let mut labels = Vec::new();
        let mut add = |part: &[f32], label: &'static str| {
            labels.push((scene.len(), scene.len() + part.len(), label));
            scene.extend_from_slice(part);
        };
        let both: Vec<f32> = (0..len).map(|i| a[i] + 0.7 * b[(i + 8_000) % b.len()]).collect();
        add(&a[..len], "A alone");
        add(&silence, "quiet");
        add(&b[..len], "B alone");
        add(&silence, "quiet");
        add(&both, "A + B");
        add(&silence, "quiet");
        add(&a[len.min(a.len() - 1) / 2..len], "A again");
        let (mut enroll, mut chunk) = load(&default_dir(), &runtime).expect("models");
        for chunk_ms in [20usize, 40, 80] {
            let mut stream = Stream::new(&mut enroll, &reference).expect("enroll");
            let step = chunk_ms * 16;
            let mut out = Vec::with_capacity(scene.len());
            let started = std::time::Instant::now();
            for piece in scene.chunks(step) {
                out.extend(stream.push(&mut chunk, piece).expect("run"));
            }
            let busy = started.elapsed().as_secs_f32();
            let audio = scene.len() as f32 / 16_000.0;
            eprintln!(
                "chunk {chunk_ms} ms: {:.2} s of work for {:.2} s of audio = {:.0}% of one core; out {} of {}",
                busy,
                audio,
                100.0 * busy / audio,
                out.len(),
                scene.len()
            );
            if chunk_ms != 40 {
                continue;
            }
            // Delay between input and output, by correlation of envelopes.
            let frame = 320; // 20 ms
            let env = |x: &[f32]| -> Vec<f32> {
                x.chunks(frame).map(|c| c.iter().map(|s| s * s).sum::<f32>() / c.len() as f32).collect()
            };
            let ein = env(&scene);
            let eout = env(&out);
            let lag = (0..10)
                .max_by(|&x, &y| {
                    let score = |d: usize| -> f32 {
                        ein.iter().zip(eout.iter().skip(d)).map(|(p, q)| p.sqrt() * q.sqrt()).sum()
                    };
                    score(x).total_cmp(&score(y))
                })
                .unwrap();
            eprintln!("output lags input by {} frames of 20 ms", lag);
            for (start, end, label) in &labels {
                let mut ratios: Vec<f32> = Vec::new();
                for f in start / frame..end / frame {
                    let (Some(i), Some(o)) = (ein.get(f), eout.get(f + lag)) else { continue };
                    if *i > 1.0e-5 {
                        ratios.push(10.0 * (o.max(1.0e-12) / i).log10());
                    }
                }
                ratios.sort_by(|x, y| x.total_cmp(y));
                if ratios.is_empty() {
                    eprintln!("{label:>8}: no speech frames");
                    continue;
                }
                let q = |p: f32| ratios[((ratios.len() - 1) as f32 * p) as usize];
                eprintln!(
                    "{label:>8}: {} speech frames, out/in dB  10%={:.1}  median={:.1}  90%={:.1}",
                    ratios.len(),
                    q(0.1),
                    q(0.5),
                    q(0.9)
                );
            }
            // Gate simulation on 10 ms frames: smoothed energy ratio over
            // `window` frames, mapped to a gain between `open_db` (full) and
            // `closed_db` (floor), then fast-attack / slower-release smoothing.
            let frame10 = 160;
            let env10 = |x: &[f32]| -> Vec<f32> {
                x.chunks(frame10).map(|c| c.iter().map(|s| s * s).sum::<f32>()).collect()
            };
            let (i10, o10) = (env10(&scene), env10(&out));
            for &(start, end, label) in &labels {
                if label == "quiet" {
                    continue;
                }
                let mut line = format!("{label:>8} per 100 ms (level dB / out-in dB):");
                for f in (start / frame10..end / frame10).step_by(10) {
                    let top = (f + 10).min(i10.len()).min(o10.len());
                    let si: f32 = i10[f..top].iter().sum();
                    let so: f32 = o10[f..top].iter().sum();
                    if si < 1.0e-4 {
                        line += " .";
                    } else {
                        line += &format!(" {:.0}/{:.1}", 10.0 * (si / 1600.0).log10(), 10.0 * (so.max(1e-12) / si).log10());
                    }
                }
                eprintln!("{line}");
            }            for (window, open_db, closed_db) in [(3usize, -0.5f32, -2.0f32), (5, -0.5, -2.5), (5, -1.0, -3.0), (8, -0.5, -2.0), (5, -0.3, -1.5)] {
                let mut gain_db = 0.0f32;
                let mut gains = Vec::with_capacity(i10.len());
                for f in 0..i10.len() {
                    let from = f.saturating_sub(window - 1);
                    let si: f32 = i10[from..=f].iter().sum();
                    let so: f32 = o10[from..=f.min(o10.len() - 1)].iter().sum();
                    // Too quiet to judge: hold the last decision.
                    let target = if si < 1.0e-4 * window as f32 {
                        gain_db
                    } else {
                        let ratio = 10.0 * (so.max(1.0e-12) / si).log10();
                        let t = ((ratio - closed_db) / (open_db - closed_db)).clamp(0.0, 1.0);
                        -35.0 * (1.0 - t)
                    };
                    // Attack (opening) 10 ms, release (closing) 40 ms, per 10 ms frame.
                    let k = if target > gain_db { 0.63 } else { 0.22 };
                    gain_db += (target - gain_db) * k;
                    gains.push(gain_db);
                }
                let mut line = format!("gate w={window} open {open_db} closed {closed_db}:");
                for (start, end, label) in &labels {
                    let (a, b) = (start / frame10, end / frame10);
                    let mut sin = 0.0f32;
                    let mut sout = 0.0f32;
                    for f in a..b.min(gains.len()) {
                        sin += i10[f];
                        sout += i10[f] * 10f32.powf(gains[f] / 10.0);
                    }
                    if sin > 1.0e-3 {
                        line += &format!("  {label} {:+.1} dB", 10.0 * (sout / sin).log10());
                    }
                }
                // Time from B's first loud frame until the gain is below -20 dB.
                let (bs, be, _) = labels[2];
                let first = (bs / frame10..be / frame10).find(|&f| i10[f] > 1.0e-3).unwrap_or(bs / frame10);
                let closed = (first..be / frame10).find(|&f| gains[f] < -20.0);
                line += &format!("  | closes on B in {}", closed.map_or("never".into(), |c| format!("{} ms", (c - first) * 10)));
                // Worst dip on A alone (any 100 ms stretch).
                let (as_, ae, _) = labels[0];
                let worst = gains[as_ / frame10..ae / frame10]
                    .windows(10)
                    .map(|w| w.iter().sum::<f32>() / 10.0)
                    .fold(0.0f32, f32::min);
                line += &format!("  | worst 100 ms on A {:.1} dB", worst);
                eprintln!("{line}");
            }
        }
    }
}