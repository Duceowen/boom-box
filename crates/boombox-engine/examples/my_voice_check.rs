// Copyright (C) 2026 BoomBox contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Checks My voice end to end with two talkers. Enrolls from one file, then
//! plays a scene through two mixers side by side in real time: one with My
//! voice enrolled, one with the same noise model but no voice check (the
//! noise model alone). Prints, for each part of the scene, how much the
//! voice check changed the level, how fast it turned the other talker down,
//! and whether the top of the band (8 kHz and up) kept its share.
//!
//! Usage: cargo run --release -p boombox-engine --example my_voice_check --
//!        <enroll-you.wav> <you.wav> <other.wav>
//!
//! WAV files: 16-bit PCM, 48 kHz. Needs ORT_DYLIB_PATH, BOOMBOX_SPEAKER_MODEL
//! and BOOMBOX_VOXLOCK_DIR (or the files next to the example binary).

use std::path::Path;
use std::time::{Duration, Instant};

use boombox_config::Config;
use boombox_dsp::{Biquad, FilterKind, VoiceMode, SAMPLE_RATE};
use boombox_engine::{DspParams, Mixer, BLOCK_FRAMES};

const RATE: usize = 48_000;

/// Prints the models' own log lines (CPU use, falling behind).
struct Print;
impl log::Log for Print {
    fn enabled(&self, _: &log::Metadata) -> bool {
        true
    }
    fn log(&self, record: &log::Record) {
        if record.target().starts_with("boombox") {
            println!("  [log] {}", record.args());
        }
    }
    fn flush(&self) {}
}

fn read_wav(path: &Path) -> Vec<f32> {
    let bytes = std::fs::read(path).unwrap_or_else(|err| panic!("{}: {err}", path.display()));
    let mut at = 12;
    let mut channels = 1usize;
    while at + 8 <= bytes.len() {
        let id = &bytes[at..at + 4];
        let size = u32::from_le_bytes(bytes[at + 4..at + 8].try_into().unwrap()) as usize;
        let body = &bytes[at + 8..(at + 8 + size).min(bytes.len())];
        if id == b"fmt " {
            channels = u16::from_le_bytes([body[2], body[3]]) as usize;
            let rate = u32::from_le_bytes(body[4..8].try_into().unwrap());
            assert_eq!(rate, 48_000, "{}: only 48 kHz", path.display());
        } else if id == b"data" {
            return body
                .chunks_exact(2 * channels)
                .map(|frame| {
                    frame
                        .chunks_exact(2)
                        .map(|s| f32::from(i16::from_le_bytes([s[0], s[1]])) / 32_768.0)
                        .sum::<f32>()
                        / channels as f32
                })
                .collect();
        }
        at += 8 + size + (size & 1);
    }
    panic!("{}: no data chunk", path.display());
}

/// Someone across the room: quieter, duller, with room sound.
fn far_away(voice: &[f32], level_db: f32) -> Vec<f32> {
    let mut low = Biquad::design(FilterKind::LowPass, 5_000.0, 0.0, 0.707, SAMPLE_RATE);
    let combs = [1_557usize, 1_617, 1_491, 1_422];
    let mut lines: Vec<Vec<f32>> = combs.iter().map(|n| vec![0.0; *n]).collect();
    let mut at = [0usize; 4];
    let allpass = [225usize, 556];
    let mut all_lines: Vec<Vec<f32>> = allpass.iter().map(|n| vec![0.0; *n]).collect();
    let mut all_at = [0usize; 2];
    let gain = 10f32.powf(level_db / 20.0);
    let mut out = Vec::with_capacity(voice.len() + RATE / 2);
    for n in 0..voice.len() + RATE / 2 {
        let dry = voice.get(n).copied().unwrap_or(0.0);
        let mut wet = 0.0;
        for (line, pos) in lines.iter_mut().zip(at.iter_mut()) {
            let delayed = line[*pos];
            line[*pos] = dry + delayed * 0.84;
            *pos = (*pos + 1) % line.len();
            wet += delayed;
        }
        wet *= 0.25;
        for (line, pos) in all_lines.iter_mut().zip(all_at.iter_mut()) {
            let delayed = line[*pos];
            let input = wet + delayed * 0.5;
            line[*pos] = input;
            *pos = (*pos + 1) % line.len();
            wet = delayed - input * 0.5;
        }
        out.push(low.process(0.35 * dry + 0.65 * wet) * gain);
    }
    out
}

struct Part {
    name: &'static str,
    start: usize,
    end: usize,
    /// The other talker starts here (for the close time).
    other_onset: Option<usize>,
}

fn scene(you: &[f32], other: &[f32]) -> (Vec<f32>, Vec<Part>) {
    let len = |x: &[f32]| x.len().min(5 * RATE);
    let (you, other) = (&you[..len(you)], &other[..len(other)]);
    let mut audio = Vec::new();
    let mut parts = Vec::new();
    let mut add = |audio: &mut Vec<f32>, clip: &[f32], name: &'static str, onset: bool| {
        let start = audio.len();
        audio.extend_from_slice(clip);
        parts.push(Part {
            name,
            start,
            end: audio.len(),
            other_onset: onset.then_some(start),
        });
    };
    let gap = |audio: &mut Vec<f32>, seconds: f32| {
        audio.extend(std::iter::repeat(0.0).take((seconds * RATE as f32) as usize))
    };
    add(&mut audio, you, "you", false);
    gap(&mut audio, 0.3);
    add(&mut audio, other, "other, right after you", true);
    gap(&mut audio, 1.0);
    let mixed: Vec<f32> = (0..you.len().min(other.len()))
        .map(|i| you[i] + 0.7 * other[(i + RATE) % other.len()])
        .collect();
    add(&mut audio, &mixed, "you + other at once", false);
    gap(&mut audio, 1.0);
    add(&mut audio, &you[..you.len() / 2], "you again", false);
    gap(&mut audio, 0.3);
    (audio, parts)
}

fn main() {
    let _ = log::set_logger(&Print).map(|()| log::set_max_level(log::LevelFilter::Info));
    let args: Vec<String> = std::env::args().skip(1).collect();
    assert!(args.len() == 3, "usage: my_voice_check <enroll-you.wav> <you.wav> <other.wav>");
    let enroll = read_wav(Path::new(&args[0]));
    let you = read_wav(Path::new(&args[1]));
    let other = read_wav(Path::new(&args[2]));

    let mut config = Config::default();
    config.mic.voice.mode = VoiceMode::MyVoice;
    let params = DspParams::from_config(&config);

    // Enroll. Enrollment counts speech, not time, so it can run fast.
    let mut mixer = Mixer::new();
    mixer.snap(&params);
    mixer.start_target_enrollment();
    let mut profile = None;
    let mut fed = 0usize;
    let started = Instant::now();
    while profile.is_none() && started.elapsed() < Duration::from_secs(60) {
        let block: Vec<f32> = (0..BLOCK_FRAMES)
            .map(|i| enroll.get(fed + i).copied().unwrap_or(0.0))
            .collect();
        fed += BLOCK_FRAMES;
        run_block(&mut mixer, &params, &block);
        if let Some(result) = mixer.take_target_enrollment() {
            profile = Some(result.unwrap_or_else(|err| panic!("enrollment failed: {err}")));
        }
        if fed > enroll.len() {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    let profile = profile.expect("enrollment did not finish");
    println!("enrolled: {} ({} numbers)", mixer.target_status(), profile.len());
    if profile.len() > 259 {
        println!("  your level {:.1} dBFS, tilt {:.1} dB", profile[257], profile[258]);
    }

    for (label, other) in [
        ("other talker next to you, same level", other.clone()),
        ("other talker across the room, 10 dB quieter", far_away(&other, -10.0)),
        ("other talker across the room, 20 dB quieter", far_away(&other, -20.0)),
    ] {
        let (audio, parts) = scene(&you, &other);
        let mut gated = Mixer::new();
        gated.snap(&params);
        // VOICEPRINT_ONLY: a profile without Voice Lock, for comparison.
        if std::env::var_os("VOICEPRINT_ONLY").is_some() {
            gated.set_target_profile(&profile[..256]);
        } else {
            gated.set_target_profile(&profile);
        }
        let mut plain = Mixer::new();
        plain.snap(&params);
        // Let Voice Lock load before the scene starts, as it would in use.
        let warm = Instant::now();
        while warm.elapsed() < Duration::from_secs(3) {
            run_block(&mut gated, &params, &vec![0.0; BLOCK_FRAMES]);
            run_block(&mut plain, &params, &vec![0.0; BLOCK_FRAMES]);
            std::thread::sleep(Duration::from_millis(10));
        }
        let mut out_gated = Vec::with_capacity(audio.len());
        let mut out_plain = Vec::with_capacity(audio.len());
        let mut sources = Vec::new();
        let mut timeline = Vec::new();
        let block_time = Duration::from_secs_f32(BLOCK_FRAMES as f32 / SAMPLE_RATE);
        let start = Instant::now();
        for (index, block) in audio.chunks(BLOCK_FRAMES).enumerate() {
            let mut padded = block.to_vec();
            padded.resize(BLOCK_FRAMES, 0.0);
            out_gated.extend(run_block(&mut gated, &params, &padded));
            out_plain.extend(run_block(&mut plain, &params, &padded));
            sources.push(gated.target_match().source);
            timeline.push(gated.target_match());
            let due = start + block_time * (index as u32 + 1);
            if let Some(wait) = due.checked_duration_since(Instant::now()) {
                std::thread::sleep(wait);
            }
        }
        report(label, &audio, &parts, &out_gated, &out_plain, &sources);
        if std::env::var_os("TIMELINE").is_some() {
            // The other talker's part, 50 ms per line: input level, what the
            // noise model let through, and the gate.
            let part = &parts[1];
            for at in (part.start.saturating_sub(RATE / 5)..part.end.min(part.start + 2 * RATE)).step_by(RATE / 20) {
                let span = RATE / 20;
                let lvl = |x: &[f32]| db(energy(&x[at..at + span]) / span as f32);
                let info = timeline[(at / BLOCK_FRAMES).min(timeline.len() - 1)];
                println!(
                    "    {:>5} ms  in {:6.1}  plain {:6.1}  gated {:6.1}  open {:.2} speaking {}",
                    (at as i64 - part.start as i64) * 1_000 / RATE as i64,
                    lvl(&audio),
                    lvl(&out_plain),
                    lvl(&out_gated),
                    info.openness,
                    info.speaking
                );
            }
        }
    }
}

fn run_block(mixer: &mut Mixer, params: &DspParams, mono: &[f32]) -> Vec<f32> {
    let silence = vec![0.0f32; BLOCK_FRAMES * 2];
    let stereo: Vec<f32> = mono.iter().flat_map(|s| [*s, *s]).collect();
    let mut headphones = vec![0.0f32; BLOCK_FRAMES * 2];
    let mut stream = vec![0.0f32; BLOCK_FRAMES * 2];
    let mut out = vec![0.0f32; BLOCK_FRAMES * 2];
    mixer.process(
        params,
        [&silence, &silence, &silence, &silence],
        &stereo,
        &mut headphones,
        &mut stream,
        &mut out,
    );
    out.chunks_exact(2).map(|pair| 0.5 * (pair[0] + pair[1])).collect()
}

fn energy(x: &[f32]) -> f32 {
    x.iter().map(|v| v * v).sum::<f32>()
}

fn db(x: f32) -> f32 {
    10.0 * x.max(1.0e-12).log10()
}

fn highband(x: &[f32]) -> Vec<f32> {
    let mut a = Biquad::design(FilterKind::HighPass, 8_000.0, 0.0, 0.707, SAMPLE_RATE);
    let mut b = Biquad::design(FilterKind::HighPass, 8_000.0, 0.0, 0.707, SAMPLE_RATE);
    x.iter().map(|v| b.process(a.process(*v))).collect()
}

fn report(
    label: &str,
    input: &[f32],
    parts: &[Part],
    gated: &[f32],
    plain: &[f32],
    sources: &[boombox_dsp::MatchSource],
) {
    println!("\n{label}");
    let n = gated.len().min(plain.len());
    // Added delay: where the two outputs line up best.
    let mut best = (0i64, f32::MIN);
    for lag in -480i64..=480 {
        let mut sum = 0.0;
        for i in (RATE..n - RATE).step_by(7) {
            let j = (i as i64 + lag) as usize;
            sum += plain[i] * gated[j];
        }
        if sum > best.1 {
            best = (lag, sum);
        }
    }
    println!("  delay added by the voice check: {} samples", best.0);
    let lock_blocks = sources
        .iter()
        .filter(|s| **s == boombox_dsp::MatchSource::VoiceLock)
        .count();
    println!(
        "  Voice Lock decided {:.0}% of the time",
        100.0 * lock_blocks as f32 / sources.len().max(1) as f32
    );
    let (high_gated, high_plain) = (highband(gated), highband(plain));
    let frame = 480;
    for part in parts {
        let end = part.end.min(n);
        // Only frames with real speech in the input count.
        let mut e_in = 0.0;
        let (mut e_g, mut e_p, mut h_g, mut h_p) = (0.0, 0.0, 0.0, 0.0);
        let mut at = part.start;
        while at + frame <= end {
            if db(energy(&input[at..at + frame]) / frame as f32) > -50.0 {
                e_in += energy(&input[at..at + frame]);
                e_g += energy(&gated[at..at + frame]);
                e_p += energy(&plain[at..at + frame]);
                h_g += energy(&high_gated[at..at + frame]);
                h_p += energy(&high_plain[at..at + frame]);
            }
            at += frame;
        }
        let _ = e_in;
        print!(
            "  {:<26} level vs noise model alone {:+6.1} dB, 8 kHz+ band {:+6.1} dB (its share of the plain output {:+5.1} dB)",
            part.name,
            db(e_g) - db(e_p),
            db(h_g) - db(h_p),
            db(h_p) - db(e_p),
        );
        if let Some(onset) = part.other_onset {
            // From the first loud frame of the other talker until the gate is
            // 20 dB down, frame by frame.
            let first = (onset..end - frame)
                .step_by(frame)
                .find(|&at| db(energy(&input[at..at + frame]) / frame as f32) > -45.0)
                .unwrap_or(onset);
            let closed = (first..end - frame).step_by(frame).find(|&at| {
                let p = energy(&plain[at..at + frame]);
                p > 1.0e-7 && db(energy(&gated[at..at + frame])) - db(p) < -20.0
            });
            match closed {
                Some(at) => print!(", 20 dB down after {} ms", (at - first) * 1_000 / RATE),
                None => print!(", never 20 dB down"),
            }
        }
        println!();
    }
}
