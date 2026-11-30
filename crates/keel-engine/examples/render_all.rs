// Copyright (C) 2026 Boom-Box contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! One-time audition: runs every source through the real mixer at once, then
//! each source alone, and writes WAV files plus level numbers.
//!
//! Usage: cargo run -p boombox-engine --example render_all -- <output dir>

use std::f32::consts::TAU;
use std::path::{Path, PathBuf};

use boombox_config::Config;
use boombox_dsp::SAMPLE_RATE;
use boombox_engine::{DspParams, Mixer, BLOCK_FRAMES};

const SECONDS: f32 = 10.0;
const NAMES: [&str; 4] = ["game", "chat", "media", "aux"];

fn source(kind: usize, frames: usize) -> Vec<f32> {
    let mut out = vec![0.0f32; frames * 2];
    for frame in 0..frames {
        let t = frame as f32 / SAMPLE_RATE;
        let v = match kind {
            // Game: quiet bed with a loud burst every 2 seconds.
            0 => {
                let level = if t % 2.0 < 0.2 { 0.5 } else { 0.08 };
                (TAU * 300.0 * t).sin() * level
            }
            // Chat: speech-like syllables, silent from 4 s to 5 s.
            1 => {
                let talking = !(4.0..5.0).contains(&t);
                let syllable = 0.5 + 0.5 * (TAU * 4.0 * t).sin();
                if talking {
                    (TAU * 180.0 * t).sin() * 0.15 * syllable
                } else {
                    0.0
                }
            }
            // Media: a steady two-tone bed.
            2 => ((TAU * 440.0 * t).sin() + (TAU * 660.0 * t).sin()) * 0.15,
            // Aux: short chimes.
            _ => {
                if t % 1.5 < 0.1 {
                    (TAU * 880.0 * t).sin() * 0.3
                } else {
                    0.0
                }
            }
        };
        out[frame * 2] = v;
        out[frame * 2 + 1] = v;
    }
    out
}

fn mic_source(frames: usize) -> Vec<f32> {
    let mut out = vec![0.0f32; frames * 2];
    for frame in 0..frames {
        let t = frame as f32 / SAMPLE_RATE;
        let syllable = 0.5 + 0.5 * (TAU * 3.0 * t).sin();
        let v = (TAU * 140.0 * t).sin() * 0.1 * syllable;
        out[frame * 2] = v;
        out[frame * 2 + 1] = v;
    }
    out
}

struct Render {
    headphones: Vec<f32>,
    stream: Vec<f32>,
    mic: Vec<f32>,
}

fn render(config: &Config, inputs: [&[f32]; 4], mic: &[f32]) -> Render {
    let params = DspParams::from_config(config);
    let mut mixer = Mixer::new();
    mixer.snap(&params);
    let n = inputs[0].len();
    let block = BLOCK_FRAMES * 2;
    let mut out = Render {
        headphones: vec![0.0; n],
        stream: vec![0.0; n],
        mic: vec![0.0; n],
    };
    let mut offset = 0;
    while offset < n {
        let end = (offset + block).min(n);
        let slices = [
            &inputs[0][offset..end],
            &inputs[1][offset..end],
            &inputs[2][offset..end],
            &inputs[3][offset..end],
        ];
        mixer.process(
            &params,
            slices,
            &mic[offset..end],
            &mut out.headphones[offset..end],
            &mut out.stream[offset..end],
            &mut out.mic[offset..end],
        );
        offset = end;
    }
    out
}

fn report(label: &str, samples: &[f32]) {
    let peak = samples.iter().fold(0.0f32, |m, s| m.max(s.abs()));
    let rms = (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt();
    let over = samples.iter().filter(|s| s.abs() > 0.99).count();
    let bad = samples.iter().filter(|s| !s.is_finite()).count();
    let db = 20.0 * peak.max(1.0e-9).log10();
    println!(
        "{label:<14} peak {peak:.3} ({db:6.1} dBFS)  rms {rms:.4}  over 0.99: {over}  non-finite: {bad}"
    );
}

fn write_wav(path: &Path, samples: &[f32]) {
    let rate = SAMPLE_RATE as u32;
    let data_len = (samples.len() * 2) as u32;
    let mut bytes = Vec::with_capacity(44 + data_len as usize);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&2u16.to_le_bytes());
    bytes.extend_from_slice(&rate.to_le_bytes());
    bytes.extend_from_slice(&(rate * 4).to_le_bytes());
    bytes.extend_from_slice(&4u16.to_le_bytes());
    bytes.extend_from_slice(&16u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data_len.to_le_bytes());
    for sample in samples {
        let value = (sample.clamp(-1.0, 1.0) * 32767.0) as i16;
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    std::fs::write(path, bytes).expect("write wav");
}

fn main() {
    let dir = PathBuf::from(std::env::args().nth(1).unwrap_or_else(|| "render".into()));
    std::fs::create_dir_all(&dir).expect("create output dir");
    let frames = (SECONDS * SAMPLE_RATE) as usize;

    let mut config = Config::default();
    config.channels[2].background_mode = true;
    println!(
        "game auto-level: {}, media background: {}, master: {:.2}",
        config.channels[0].auto_level, config.channels[2].background_mode, config.master_volume
    );

    let sources: Vec<Vec<f32>> = (0..4).map(|k| source(k, frames)).collect();
    let mic = mic_source(frames);
    let silence = vec![0.0f32; frames * 2];

    let all = render(
        &config,
        [&sources[0], &sources[1], &sources[2], &sources[3]],
        &mic,
    );
    println!("--- all sources at once ---");
    report("headphones", &all.headphones);
    report("stream", &all.stream);
    report("mic cleaned", &all.mic);
    write_wav(&dir.join("all_at_once.wav"), &all.headphones);
    write_wav(&dir.join("stream_mix.wav"), &all.stream);
    write_wav(&dir.join("mic_cleaned.wav"), &all.mic);

    println!("--- each source alone ---");
    for (index, name) in NAMES.iter().enumerate() {
        let mut inputs: [&[f32]; 4] = [&silence, &silence, &silence, &silence];
        inputs[index] = &sources[index];
        let solo = render(&config, inputs, &silence);
        report(name, &solo.headphones);
        write_wav(&dir.join(format!("solo_{name}.wav")), &solo.headphones);
    }
    let solo_mic = render(
        &config,
        [&silence, &silence, &silence, &silence],
        &mic,
    );
    report("mic alone", &solo_mic.mic);
    write_wav(&dir.join("solo_mic.wav"), &solo_mic.mic);

    println!("wrote WAV files to {}", dir.display());
}
