// Copyright (C) 2026 BoomBox contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Measures how far behind the microphone output runs in each voice mode.
//!
//! A speech-like signal (a pitched buzz through three vowel resonances, in
//! syllables of uneven length) goes through the real mixer in real time. The
//! delay is the lag where the output's loudness envelope best matches the
//! input's. Matching envelopes rather than waveforms keeps the answer stable
//! when a noise model changes the phase.
//!
//! Usage: cargo run --release -p boombox-engine --example mic_delay
//!        [microphone | denoise | my_voice ...]
//!
//! With the voiceprint model in the environment (BOOMBOX_SPEAKER_MODEL and
//! ORT_DYLIB_PATH), `my_voice` also loads a voiceprint that matches nobody, so
//! the test voice counts as someone else. It then reports how long the check
//! took to turn that voice down.

use std::time::{Duration, Instant};

use boombox_config::Config;
use boombox_dsp::{VoiceMode, SAMPLE_RATE};
use boombox_engine::{DspParams, Mixer, BLOCK_FRAMES};

const SECONDS: f32 = 8.0;
/// Only the last part is measured, after the models have warmed up.
const MEASURE_FROM: f32 = 3.0;
const MAX_LAG_MS: f32 = 800.0;

struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> f32 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        ((self.0 >> 40) as f32 / (1u64 << 24) as f32) * 2.0 - 1.0
    }
}

struct Resonator {
    a1: f32,
    a2: f32,
    gain: f32,
    y1: f32,
    y2: f32,
}

impl Resonator {
    fn new(freq: f32, bandwidth: f32) -> Self {
        let r = (-std::f32::consts::PI * bandwidth / SAMPLE_RATE).exp();
        let theta = std::f32::consts::TAU * freq / SAMPLE_RATE;
        Self {
            a1: 2.0 * r * theta.cos(),
            a2: -r * r,
            gain: 1.0 - r,
            y1: 0.0,
            y2: 0.0,
        }
    }

    fn process(&mut self, x: f32) -> f32 {
        let y = self.gain * x + self.a1 * self.y1 + self.a2 * self.y2;
        self.y2 = self.y1;
        self.y1 = y;
        y
    }
}

/// Mono speech-like test signal: silence for the first second, then syllables.
fn voice(frames: usize, seed: u64) -> Vec<f32> {
    let mut rng = Lcg(seed);
    let mut formants = [
        Resonator::new(700.0, 90.0),
        Resonator::new(1_200.0, 110.0),
        Resonator::new(2_600.0, 160.0),
    ];
    let mut out = vec![0.0f32; frames];
    let mut phase = 0.0f32;
    let mut pitch = 130.0f32;
    let mut syllable_left = 0usize;
    let mut syllable_len = 1usize;
    let mut talking = false;
    let start = SAMPLE_RATE as usize;
    for (i, sample) in out.iter_mut().enumerate().skip(start) {
        if syllable_left == 0 {
            talking = !talking;
            let base = if talking { 0.12 } else { 0.06 };
            syllable_len = ((base + 0.25 * (rng.next() * 0.5 + 0.5)) * SAMPLE_RATE) as usize;
            syllable_left = syllable_len;
            pitch = 110.0 + 50.0 * (rng.next() * 0.5 + 0.5);
        }
        syllable_left -= 1;
        let progress = 1.0 - syllable_left as f32 / syllable_len as f32;
        let env = if talking {
            (std::f32::consts::PI * progress).sin().max(0.0).powf(0.6)
        } else {
            0.0
        };
        phase += pitch * (1.0 + 0.01 * rng.next()) / SAMPLE_RATE;
        let pulse = if phase >= 1.0 {
            phase -= 1.0;
            1.0
        } else {
            0.0
        };
        let excitation = pulse + 0.02 * rng.next();
        let shaped: f32 = formants.iter_mut().map(|f| f.process(excitation)).sum();
        let _ = i;
        *sample = shaped * env * 1.5;
    }
    let peak = out.iter().fold(0.0f32, |m, s| m.max(s.abs())).max(1e-9);
    for sample in &mut out {
        *sample *= 0.3 / peak;
    }
    out
}

/// Rectified loudness, smoothed over about 2 ms, then decimated to 1 kHz.
fn envelope(mono: &[f32]) -> Vec<f32> {
    let coeff = 1.0 - (-1.0 / (0.002 * SAMPLE_RATE)).exp();
    let mut env = 0.0f32;
    let step = (SAMPLE_RATE / 1_000.0) as usize;
    let mut out = Vec::with_capacity(mono.len() / step + 1);
    for (i, sample) in mono.iter().enumerate() {
        env += (sample.abs() - env) * coeff;
        if i % step == 0 {
            out.push(env);
        }
    }
    out
}

/// Lag in milliseconds where `output` best matches `input`, and how well.
fn best_lag(input: &[f32], output: &[f32], from_ms: usize) -> (usize, f32) {
    let a = envelope(input);
    let b = envelope(output);
    let max_lag = MAX_LAG_MS as usize;
    let end = a.len().min(b.len()).saturating_sub(max_lag);
    let norm = |v: &[f32]| v.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-12);
    let mut best = (0usize, -1.0f32);
    for lag in 0..max_lag {
        let x = &a[from_ms..end];
        let y = &b[from_ms + lag..end + lag];
        let score = x.iter().zip(y).map(|(p, q)| p * q).sum::<f32>() / (norm(x) * norm(y));
        if score > best.1 {
            best = (lag, score);
        }
    }
    best
}

/// The settings a run uses: the mode, and noise reduction for Microphone.
#[derive(Clone, Copy)]
struct Setup {
    name: &'static str,
    mode: VoiceMode,
    denoise: bool,
}

const SETUPS: [Setup; 3] = [
    Setup { name: "microphone", mode: VoiceMode::Microphone, denoise: false },
    Setup { name: "denoise", mode: VoiceMode::Microphone, denoise: true },
    Setup { name: "my_voice", mode: VoiceMode::MyVoice, denoise: false },
];

/// A voiceprint that matches nobody, so the test voice counts as someone else.
fn fake_profile(seed: u64) -> Vec<f32> {
    let mut rng = Lcg(seed);
    (0..256).map(|_| rng.next()).collect()
}

/// When the output first falls well below its level at the start of speech:
/// how long the voiceprint check took to turn a different voice down.
fn turned_down_after_ms(input: &[f32], output: &[f32]) -> Option<usize> {
    let window = (SAMPLE_RATE / 50.0) as usize; // 20 ms
    let start = SAMPLE_RATE as usize; // speech starts at 1 s
    let rms = |v: &[f32]| (v.iter().map(|x| x * x).sum::<f32>() / v.len() as f32).sqrt();
    let mut baseline: Vec<f32> = Vec::new();
    let mut at = start;
    while at + window <= input.len().min(output.len()) {
        let level_in = rms(&input[at..at + window]);
        if level_in > 0.01 {
            let ratio = 20.0 * (rms(&output[at..at + window]) / level_in).max(1e-9).log10();
            if baseline.len() < 5 {
                baseline.push(ratio);
            } else {
                let base = baseline.iter().sum::<f32>() / baseline.len() as f32;
                if ratio < base - 15.0 {
                    return Some((at - start) * 1_000 / SAMPLE_RATE as usize);
                }
            }
        }
        at += window;
    }
    None
}

fn measure(setup: Setup, mic: &[f32]) {
    let mut config = Config::default();
    config.mic.voice.mode = setup.mode;
    config.mic.voice.denoise = setup.denoise;
    let params = DspParams::from_config(&config);
    let mut mixer = Mixer::new();
    let with_profile = std::env::var_os("BOOMBOX_SPEAKER_MODEL").is_some();
    if with_profile {
        mixer.set_target_profile(&fake_profile(7));
    }
    mixer.snap(&params);

    let frames = mic.len();
    let stereo: Vec<f32> = mic.iter().flat_map(|s| [*s, *s]).collect();
    let silence = vec![0.0f32; frames * 2];
    let mut headphones = vec![0.0f32; frames * 2];
    let mut stream = vec![0.0f32; frames * 2];
    let mut out = vec![0.0f32; frames * 2];
    let block = BLOCK_FRAMES * 2;
    let block_time = Duration::from_secs_f32(BLOCK_FRAMES as f32 / SAMPLE_RATE);
    let started = Instant::now();
    let mut offset = 0;
    let mut blocks = 0u32;
    let mut last_status = String::new();
    while offset < stereo.len() {
        let end = (offset + block).min(stereo.len());
        let inputs = [
            &silence[offset..end],
            &silence[offset..end],
            &silence[offset..end],
            &silence[offset..end],
        ];
        mixer.process(
            &params,
            inputs,
            &stereo[offset..end],
            &mut headphones[offset..end],
            &mut stream[offset..end],
            &mut out[offset..end],
        );
        offset = end;
        blocks += 1;
        if std::env::var_os("MIC_DELAY_VERBOSE").is_some() {
            let status = mixer.target_status().to_string();
            if status != last_status {
                println!("  {:>5} ms  {status}", offset / 2 * 1_000 / SAMPLE_RATE as usize);
                last_status = status;
            }
        }
        // Real time, so threaded models see audio at the speed they would live.
        let due = started + block_time * blocks;
        if let Some(wait) = due.checked_duration_since(Instant::now()) {
            std::thread::sleep(wait);
        }
    }
    let out_mono: Vec<f32> = out.chunks_exact(2).map(|p| 0.5 * (p[0] + p[1])).collect();
    let (lag, score) = best_lag(mic, &out_mono, (MEASURE_FROM * 1_000.0) as usize);
    let from = (MEASURE_FROM * SAMPLE_RATE) as usize;
    let rms = |v: &[f32]| (v.iter().map(|x| x * x).sum::<f32>() / v.len() as f32).sqrt();
    let level_db = 20.0 * (rms(&out_mono[from..]) / rms(&mic[from..]).max(1e-9)).max(1e-9).log10();
    let turned_down = if with_profile && setup.mode == VoiceMode::MyVoice {
        match turned_down_after_ms(mic, &out_mono) {
            Some(ms) => format!("   other voice turned down after {ms} ms"),
            None => "   other voice never turned down".into(),
        }
    } else {
        String::new()
    };
    println!(
        "{:<11} delay {:>4} ms   match {:.2}   level {:>6.1} dB{}   status: {}",
        setup.name,
        lag,
        score,
        level_db,
        turned_down,
        mixer.target_status()
    );
}

fn main() {
    let names: Vec<String> = std::env::args().skip(1).collect();
    let setups: Vec<Setup> = if names.is_empty() {
        SETUPS.to_vec()
    } else {
        names
            .iter()
            .map(|name| {
                SETUPS
                    .into_iter()
                    .find(|setup| setup.name == name)
                    .unwrap_or_else(|| panic!("unknown mode {name}; use microphone, denoise or my_voice"))
            })
            .collect()
    };
    let mic = voice((SECONDS * SAMPLE_RATE) as usize, 42);
    for setup in setups {
        measure(setup, &mic);
    }
}
