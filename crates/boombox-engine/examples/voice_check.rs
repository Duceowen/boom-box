// Copyright (C) 2026 BoomBox contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Checks My voice on real recordings: enroll from one file, then play
//! another through the mixer in real time and report how much of the speech
//! the voiceprint check turned down.
//!
//! Usage: cargo run --release -p boombox-engine --example voice_check --
//!        <enroll.wav> <test.wav> [<test.wav> ...]
//!
//! WAV files must be 16-bit PCM at 48 kHz, mono or stereo. Needs
//! BOOMBOX_SPEAKER_MODEL and ORT_DYLIB_PATH pointing at the voiceprint model
//! and ONNX Runtime. Use your own voice for both files to check you are not
//! muted, or someone else's for the test file to check they are.

use std::path::Path;
use std::time::{Duration, Instant};

use boombox_config::Config;
use boombox_dsp::{VoiceMode, SAMPLE_RATE};
use boombox_engine::{DspParams, Mixer, BLOCK_FRAMES};

fn read_wav(path: &Path) -> Vec<f32> {
    let bytes = std::fs::read(path).unwrap_or_else(|err| panic!("{}: {err}", path.display()));
    assert_eq!(&bytes[0..4], b"RIFF", "{} is not a WAV file", path.display());
    let mut at = 12;
    let mut channels = 1usize;
    let mut bits = 16u16;
    let mut rate = 48_000u32;
    while at + 8 <= bytes.len() {
        let id = &bytes[at..at + 4];
        let size = u32::from_le_bytes(bytes[at + 4..at + 8].try_into().unwrap()) as usize;
        let body = &bytes[at + 8..(at + 8 + size).min(bytes.len())];
        if id == b"fmt " {
            channels = u16::from_le_bytes([body[2], body[3]]) as usize;
            rate = u32::from_le_bytes(body[4..8].try_into().unwrap());
            bits = u16::from_le_bytes([body[14], body[15]]);
        } else if id == b"data" {
            assert_eq!(bits, 16, "{}: only 16-bit PCM is supported", path.display());
            assert_eq!(rate, 48_000, "{}: only 48 kHz is supported", path.display());
            return body
                .chunks_exact(2 * channels)
                .map(|frame| {
                    let sum: f32 = frame
                        .chunks_exact(2)
                        .map(|s| i16::from_le_bytes([s[0], s[1]]) as f32 / 32_768.0)
                        .sum();
                    sum / channels as f32
                })
                .collect();
        }
        at += 8 + size + (size & 1);
    }
    panic!("{}: no data chunk", path.display());
}

/// Feeds mono audio through the mixer in real time. `each_block` sees the
/// mixer after every block, with the block's input and output.
fn play(
    mixer: &mut Mixer,
    params: &DspParams,
    mono: &[f32],
    mut each_block: impl FnMut(&mut Mixer, &[f32], &[f32]) -> bool,
) {
    let block = BLOCK_FRAMES;
    let silence = vec![0.0f32; block * 2];
    let mut stereo = vec![0.0f32; block * 2];
    let mut headphones = vec![0.0f32; block * 2];
    let mut stream = vec![0.0f32; block * 2];
    let mut out = vec![0.0f32; block * 2];
    let mut out_mono = vec![0.0f32; block];
    let block_time = Duration::from_secs_f32(block as f32 / SAMPLE_RATE);
    let started = Instant::now();
    for (index, chunk) in mono.chunks_exact(block).enumerate() {
        for (pair, sample) in stereo.chunks_exact_mut(2).zip(chunk) {
            pair[0] = *sample;
            pair[1] = *sample;
        }
        mixer.process(
            params,
            [&silence, &silence, &silence, &silence],
            &stereo,
            &mut headphones,
            &mut stream,
            &mut out,
        );
        for (dst, pair) in out_mono.iter_mut().zip(out.chunks_exact(2)) {
            *dst = 0.5 * (pair[0] + pair[1]);
        }
        if !each_block(mixer, chunk, &out_mono) {
            return;
        }
        let due = started + block_time * (index as u32 + 1);
        if let Some(wait) = due.checked_duration_since(Instant::now()) {
            std::thread::sleep(wait);
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    assert!(args.len() >= 2, "usage: voice_check <enroll.wav> <test.wav> ...");
    let mut config = Config::default();
    config.mic.voice.mode = VoiceMode::MyVoice;
    let params = DspParams::from_config(&config);

    let enroll_audio = read_wav(Path::new(&args[0]));
    let mut mixer = Mixer::new();
    mixer.snap(&params);
    mixer.start_target_enrollment();
    let mut profile = None;
    play(&mut mixer, &params, &enroll_audio, |mixer, _, _| {
        if let Some(result) = mixer.take_target_enrollment() {
            profile = Some(result);
            return false;
        }
        true
    });
    let profile = match profile {
        Some(Ok(profile)) => profile,
        Some(Err(err)) => panic!("enrollment failed: {err}"),
        None => panic!("enrollment did not finish: {}", mixer.target_status()),
    };
    println!("enrolled from {}: {}", args[0], mixer.target_status());

    for test in &args[1..] {
        let audio = read_wav(Path::new(test));
        let mut mixer = Mixer::new();
        mixer.snap(&params);
        mixer.set_target_profile(&profile);
        let mut last = String::new();
        let mut blocks = 0usize;
        let mut speech = 0usize;
        let mut muted = 0usize;
        println!("{test}:");
        play(&mut mixer, &params, &audio, |mixer, input, output| {
            blocks += 1;
            let status = mixer.target_status().to_string();
            if status != last {
                println!("  {:>6} ms  {status}", blocks * BLOCK_FRAMES * 1_000 / SAMPLE_RATE as usize);
                last = status;
            }
            let rms = |v: &[f32]| (v.iter().map(|x| x * x).sum::<f32>() / v.len() as f32).sqrt();
            // Count only blocks with clear speech on the raw mic.
            if rms(input) > 0.003 {
                speech += 1;
                if last.starts_with("Another voice") {
                    muted += 1;
                }
            }
            let _ = output;
            true
        });
        let seconds = |n: usize| n as f32 * BLOCK_FRAMES as f32 / SAMPLE_RATE;
        println!(
            "  speech {:.1} s, turned down {:.1} s ({:.0}%)",
            seconds(speech),
            seconds(muted),
            100.0 * muted as f32 / speech.max(1) as f32
        );
    }
}
