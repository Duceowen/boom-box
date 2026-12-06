// Copyright (C) 2026 BoomBox contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Microphone voice cleaning. Everything here is local: the weights are
//! compiled into the program, and nothing is uploaded.
//!
//! Three strengths, chosen because they fail in different ways:
//!
//! * **Light** is RNNoise (via the `nnnoiseless` crate, a Rust port of the
//!   Xiph model). It is cheap, about one percent of a core, and good at fans,
//!   hiss, and keyboard noise. It treats other people talking as speech, so it
//!   leaves them in.
//! * **Strong** is DeepFilterNet3 (via `dfn3_rs`, weights embedded). It costs
//!   more CPU and about 30 ms of delay, and it handles televisions, clatter,
//!   and messy rooms better than the light model.
//! * **Isolate** is the Hush model (via `hush-vani`). It is a DeepFilterNet3
//!   derivative trained to turn down background speech as well as noise. It
//!   runs at 16 kHz, so BoomBox averages the 48 kHz microphone down and holds
//!   each result for three samples on the way back. A person talking as loudly
//!   as you, into the same microphone, is still part of the signal. This is
//!   near-field preference, not a guess about who someone is.
//!
//! Latency, measured as algorithmic delay before the rest of the mixer:
//!
//! * Light: one 10 ms frame, plus up to one extra frame of buffering (~20 ms).
//! * Strong: the model's 30 ms lookahead, plus up to 10 ms of buffering (~40 ms).
//! * Isolate: the model's 10 ms hop at 16 kHz, plus up to 10 ms of buffering (~20 ms).
//!
//! The cleaner always returns the same number of samples it was given. The
//! first few milliseconds are silence while the frame buffer fills. After that
//! the delay stays constant, which keeps the gate and the compressor lined up
//! with the cleaned audio.

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

use nnnoiseless::DenoiseState;
use signalsmith_stretch::Stretch;

use crate::{CompressorParams, GateParams, SAMPLE_RATE};

const FRAME: usize = 480;
const HUSH_FRAME: usize = 160;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum VoiceMode {
    #[default]
    Off,
    /// RNNoise. Low CPU.
    Light,
    /// DeepFilterNet3. Higher quality, higher CPU.
    Strong,
    /// Hush. Also turns down quieter background speech.
    Isolate,
    Target,
}

impl VoiceMode {
    pub fn label_key(self) -> &'static str {
        match self {
            VoiceMode::Off => "mic.mode.off",
            VoiceMode::Light => "mic.mode.light",
            VoiceMode::Strong => "mic.mode.strong",
            VoiceMode::Isolate => "mic.mode.isolate",
            VoiceMode::Target => "mic.mode.target",
        }
    }

    pub fn all() -> [VoiceMode; 5] {
        [
            VoiceMode::Off,
            VoiceMode::Light,
            VoiceMode::Strong,
            VoiceMode::Isolate,
            VoiceMode::Target,
        ]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MicType {
    #[default]
    Unknown,
    Headset,
    Dynamic,
    Condenser,
    Usb,
    Lavalier,
}

impl MicType {
    pub fn label_key(self) -> &'static str {
        match self {
            MicType::Unknown => "mic.type.unknown",
            MicType::Headset => "mic.type.headset",
            MicType::Dynamic => "mic.type.dynamic",
            MicType::Condenser => "mic.type.condenser",
            MicType::Usb => "mic.type.usb",
            MicType::Lavalier => "mic.type.lavalier",
        }
    }

    pub fn all() -> [MicType; 6] {
        [
            MicType::Unknown,
            MicType::Headset,
            MicType::Dynamic,
            MicType::Condenser,
            MicType::Usb,
            MicType::Lavalier,
        ]
    }

    pub fn detect(name: &str) -> MicType {
        let name = name.to_ascii_lowercase();
        if name.contains("lavalier") || name.contains("lapel") || name.contains("clip-on") {
            MicType::Lavalier
        } else if name.contains("condenser") || name.contains("studio") {
            MicType::Condenser
        } else if name.contains("dynamic") || name.contains("sm57") || name.contains("beta") {
            MicType::Dynamic
        } else if name.contains("headset")
            || name.contains("headphone")
            || name.contains("gaming")
            || name.contains("a50")
        {
            MicType::Headset
        } else if name.contains("usb") {
            MicType::Usb
        } else {
            MicType::Unknown
        }
    }

    pub fn preset(self) -> MicPreset {
        match self {
            MicType::Unknown => MicPreset {
                highpass: true,
                compressor: CompressorParams::clean(),
                gate: GateParams::default(),
                strength: 0.85,
                target_threshold: 0.5,
            },
            MicType::Headset => MicPreset {
                highpass: true,
                compressor: CompressorParams::clean(),
                gate: GateParams::default(),
                strength: 0.85,
                target_threshold: 0.48,
            },
            MicType::Dynamic => MicPreset {
                highpass: true,
                compressor: CompressorParams {
                    threshold_db: -18.0,
                    ratio: 2.2,
                    makeup_db: 1.0,
                    ..CompressorParams::clean()
                },
                gate: GateParams {
                    enabled: true,
                    threshold_db: -50.0,
                    range_db: -12.0,
                    ..GateParams::default()
                },
                strength: 0.9,
                target_threshold: 0.52,
            },
            MicType::Condenser => MicPreset {
                highpass: true,
                compressor: CompressorParams {
                    threshold_db: -24.0,
                    ratio: 1.8,
                    ..CompressorParams::clean()
                },
                gate: GateParams {
                    enabled: true,
                    threshold_db: -58.0,
                    range_db: -10.0,
                    ..GateParams::default()
                },
                strength: 0.8,
                target_threshold: 0.46,
            },
            MicType::Usb => MicPreset {
                highpass: false,
                compressor: CompressorParams::clean(),
                gate: GateParams {
                    enabled: true,
                    threshold_db: -52.0,
                    range_db: -12.0,
                    ..GateParams::default()
                },
                strength: 0.8,
                target_threshold: 0.5,
            },
            MicType::Lavalier => MicPreset {
                highpass: true,
                compressor: CompressorParams {
                    threshold_db: -18.0,
                    ratio: 2.5,
                    makeup_db: 1.0,
                    ..CompressorParams::clean()
                },
                gate: GateParams {
                    enabled: true,
                    threshold_db: -50.0,
                    range_db: -12.0,
                    ..GateParams::default()
                },
                strength: 0.9,
                target_threshold: 0.5,
            },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MicPreset {
    pub highpass: bool,
    pub compressor: CompressorParams,
    pub gate: GateParams,
    pub strength: f32,
    pub target_threshold: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VoiceParams {
    pub mode: VoiceMode,
    /// 0 is dry. 1 is the full cleaner.
    pub strength: f32,
    pub pitch_semitones: f32,
    pub formant_semitones: f32,
    #[serde(default = "default_pitch_mix")]
    pub pitch_mix: f32,
    pub target_threshold: f32,
}

fn default_pitch_mix() -> f32 {
    1.0
}

impl Default for VoiceParams {
    fn default() -> Self {
        Self {
            mode: VoiceMode::Off,
            strength: 0.8,
            pitch_semitones: 0.0,
            formant_semitones: 0.0,
            pitch_mix: 1.0,
            target_threshold: 0.42,
        }
    }
}

/// One mono microphone cleaner. Build it before audio starts. `process` does
/// not allocate after the first time a heavy model is switched on.
pub struct VoiceCleaner {
    mode: VoiceMode,
    strength: f32,
    light: Option<DenoiseState<'static>>,
    strong: Option<dfn3_rs::Denoiser>,
    isolate: Option<hush_vani::HushStream>,
    pending: Vec<f32>,
    ready: VecDeque<f32>,
    frame_in: [f32; FRAME],
    frame_out: [f32; FRAME],
    hush_in: [f32; HUSH_FRAME],
    hush_out: [f32; HUSH_FRAME],
    shifter: Option<Stretch>,
    pitch_mix: f32,
    pitch_in: Vec<f32>,
    pitch_out: Vec<f32>,
}

impl VoiceCleaner {
    pub fn new() -> Self {
        let mut ready = VecDeque::with_capacity(FRAME * 4);
        // One frame of silence up front, so a short chunk can still be filled
        // before the first full model frame is ready. See the module docs.
        ready.extend(std::iter::repeat(0.0).take(FRAME));
        Self {
            mode: VoiceMode::Off,
            strength: 0.0,
            light: None,
            strong: None,
            isolate: None,
            pending: Vec::with_capacity(FRAME * 2),
            ready,
            frame_in: [0.0; FRAME],
            frame_out: [0.0; FRAME],
            hush_in: [0.0; HUSH_FRAME],
            hush_out: [0.0; HUSH_FRAME],
            shifter: None,
            pitch_mix: 1.0,
            pitch_in: Vec::new(),
            pitch_out: Vec::new(),
        }
    }

    pub fn set(&mut self, params: &VoiceParams) {
        let mode = params.mode;
        let strength = params.strength.clamp(0.0, 1.0);
        if mode != self.mode {
            self.mode = mode;
            self.pending.clear();
            self.ready.clear();
            self.ready.extend(std::iter::repeat(0.0).take(FRAME));
            if mode != VoiceMode::Light {
                self.light = None;
            }
            if mode != VoiceMode::Strong {
                self.strong = None;
            }
            if !matches!(mode, VoiceMode::Isolate | VoiceMode::Target) {
                self.isolate = None;
            }
        }
        self.strength = strength;
        self.pitch_mix = params.pitch_mix.clamp(0.0, 1.0);
        let pitch = params.pitch_semitones.clamp(-12.0, 12.0);
        let formant = params.formant_semitones.clamp(-12.0, 12.0);
        if self.pitch_mix <= 0.001 || (pitch.abs() < 0.01 && formant.abs() < 0.01) {
            self.shifter = None;
        } else {
            if self.shifter.is_none() {
                self.shifter = Some(Stretch::preset_cheaper(1, SAMPLE_RATE as u32));
            }
            if let Some(shifter) = self.shifter.as_mut() {
                shifter.set_transpose_factor_semitones(pitch, None);
                shifter.set_formant_factor_semitones(formant, false);
            }
        }
        if mode == VoiceMode::Strong {
            if let Some(model) = self.strong.as_mut() {
                // 0 dB is delayed dry audio. 60 dB is a deep cut.
                model.set_attenuation_limit(strength * 60.0);
            }
        }
    }

    pub fn process(&mut self, input: &[f32], output: &mut [f32]) {
        assert_eq!(input.len(), output.len());
        // Target runs the Isolate model too. The speaker gate sits in front of it,
        // and an unenrolled profile still gets isolation instead of raw audio.
        if self.mode == VoiceMode::Off || self.strength <= 0.001 {
            output.copy_from_slice(input);
            self.apply_pitch(output);
            return;
        }
        self.ensure_model();
        self.pending.extend_from_slice(input);
        while self.pending.len() >= FRAME {
            self.frame_in.copy_from_slice(&self.pending[..FRAME]);
            self.pending.drain(..FRAME);
            self.run_frame();
            self.ready.extend(self.frame_out);
        }
        for sample in output.iter_mut() {
            *sample = self.ready.pop_front().unwrap_or(0.0);
        }
        self.apply_pitch(output);
    }

    fn apply_pitch(&mut self, output: &mut [f32]) {
        let Some(shifter) = self.shifter.as_mut() else {
            return;
        };
        self.pitch_in.clear();
        self.pitch_in.extend_from_slice(output);
        self.pitch_out.resize(output.len(), 0.0);
        shifter.process(&self.pitch_in, &mut self.pitch_out);
        let dry = 1.0 - self.pitch_mix;
        for ((dst, original), shifted) in output.iter_mut().zip(&self.pitch_in).zip(&self.pitch_out)
        {
            let wet = if shifted.is_finite() {
                *shifted
            } else {
                *original
            };
            *dst = original * dry + wet * self.pitch_mix;
        }
    }

    fn ensure_model(&mut self) {
        if self.mode == VoiceMode::Light && self.light.is_none() {
            self.light = Some(*DenoiseState::new());
        }
        if self.mode == VoiceMode::Strong && self.strong.is_none() {
            let mut model = dfn3_rs::Denoiser::new();
            model.set_attenuation_limit(self.strength * 60.0);
            self.strong = Some(model);
        }
        if matches!(self.mode, VoiceMode::Isolate | VoiceMode::Target) && self.isolate.is_none() {
            match hush_vani::Hush::new() {
                Ok(model) => {
                    let mut stream = hush_vani::HushStream::new(std::sync::Arc::new(model));
                    if self.strength < 0.98 {
                        stream.set_atten_lim_db(Some((self.strength * 45.0).max(6.0)));
                    }
                    self.isolate = Some(stream);
                }
                Err(err) => {
                    log::error!("isolate model failed to load ({err}); using the strong model");
                    self.mode = VoiceMode::Strong;
                    self.ensure_model();
                }
            }
        }
    }

    fn run_frame(&mut self) {
        match self.mode {
            VoiceMode::Off => self.frame_out = self.frame_in,
            VoiceMode::Light => self.run_light(),
            VoiceMode::Strong => self.run_strong(),
            VoiceMode::Isolate | VoiceMode::Target => self.run_isolate(),
        }
    }

    fn run_light(&mut self) {
        // RNNoise expects 16-bit sample values stored in f32, not -1..1.
        let mut scaled = [0.0f32; FRAME];
        for (dst, src) in scaled.iter_mut().zip(self.frame_in) {
            *dst = (src * 32767.0).clamp(-32768.0, 32767.0);
        }
        let mut cleaned = [0.0f32; FRAME];
        let Some(light) = self.light.as_mut() else {
            self.frame_out = self.frame_in;
            return;
        };
        light.process_frame(&mut cleaned, &scaled);
        let wet = self.strength;
        let dry = 1.0 - wet;
        for i in 0..FRAME {
            let sample = (cleaned[i] / 32767.0) * wet + self.frame_in[i] * dry;
            self.frame_out[i] = if sample.is_finite() { sample } else { 0.0 };
        }
    }

    fn run_strong(&mut self) {
        let Some(model) = self.strong.as_mut() else {
            self.frame_out = self.frame_in;
            return;
        };
        model.set_attenuation_limit(self.strength * 60.0);
        let mut input = self.frame_in;
        let snr = model.process_frame(&mut input);
        let _ = snr;
        for (dst, src) in self.frame_out.iter_mut().zip(input) {
            *dst = if src.is_finite() { src } else { 0.0 };
        }
    }

    fn run_isolate(&mut self) {
        let Some(model) = self.isolate.as_mut() else {
            self.frame_out = self.frame_in;
            return;
        };
        if self.strength < 0.98 {
            model.set_atten_lim_db(Some((self.strength * 45.0).max(6.0)));
        } else {
            model.set_atten_lim_db(None);
        }
        for i in 0..HUSH_FRAME {
            let base = i * 3;
            self.hush_in[i] =
                (self.frame_in[base] + self.frame_in[base + 1] + self.frame_in[base + 2]) / 3.0;
        }
        model.process_frame(&self.hush_in, &mut self.hush_out);
        for i in 0..HUSH_FRAME {
            let sample = if self.hush_out[i].is_finite() {
                self.hush_out[i]
            } else {
                0.0
            };
            let base = i * 3;
            self.frame_out[base] = sample;
            self.frame_out[base + 1] = sample;
            self.frame_out[base + 2] = sample;
        }
    }
}

impl Default for VoiceCleaner {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rms(xs: &[f32]) -> f32 {
        let sum: f32 = xs.iter().map(|s| s * s).sum();
        (sum / xs.len() as f32).sqrt()
    }

    fn white(n: usize, amp: f32, seed: u32) -> Vec<f32> {
        let mut state = seed;
        let mut out = vec![0.0; n];
        for sample in &mut out {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            *sample = ((state >> 8) as f32 / (1 << 24) as f32) * 2.0 - 1.0;
            *sample *= amp;
        }
        out
    }

    fn render(mode: VoiceMode, strength: f32, input: &[f32]) -> Vec<f32> {
        let mut cleaner = VoiceCleaner::new();
        cleaner.set(&VoiceParams {
            mode,
            strength,
            ..VoiceParams::default()
        });
        let mut output = vec![0.0; input.len()];
        cleaner.process(input, &mut output);
        output
    }

    #[test]
    fn off_mode_is_a_copy() {
        let input = white(2_000, 0.2, 7);
        let output = render(VoiceMode::Off, 1.0, &input);
        assert_eq!(output, input);
    }

    #[test]
    fn pitch_shift_moves_a_tone_and_stays_finite() {
        let mut params = VoiceParams {
            mode: VoiceMode::Off,
            pitch_semitones: 12.0,
            ..VoiceParams::default()
        };
        let mut cleaner = VoiceCleaner::new();
        cleaner.set(&params);
        let mut output = vec![0.0; 48_000];
        let mut input = vec![0.0; 48_000];
        for (index, sample) in input.iter_mut().enumerate() {
            *sample = (std::f32::consts::TAU * 220.0 * index as f32 / 48_000.0).sin() * 0.2;
        }
        for chunk in input.chunks_exact(256).zip(output.chunks_exact_mut(256)) {
            cleaner.process(chunk.0, chunk.1);
        }
        assert!(output.iter().all(|sample| sample.is_finite()));
        let tail = &output[24_000..];
        let energy: f32 = tail.iter().map(|sample| sample * sample).sum();
        assert!(energy > 0.01, "pitch shifter produced silence");
        params.pitch_semitones = 0.0;
        cleaner.set(&params);
        let mut bypass = vec![0.0; 256];
        cleaner.process(&[0.25; 256], &mut bypass);
        assert_eq!(bypass, [0.25; 256]);
    }

    #[test]
    fn zero_pitch_mix_is_an_exact_dry_copy() {
        let mut cleaner = VoiceCleaner::new();
        cleaner.set(&VoiceParams {
            mode: VoiceMode::Off,
            pitch_semitones: 7.0,
            formant_semitones: -3.0,
            pitch_mix: 0.0,
            ..VoiceParams::default()
        });
        let input = white(2_000, 0.2, 11);
        let mut output = vec![0.0; input.len()];
        cleaner.process(&input, &mut output);
        assert_eq!(output, input);
    }

    #[test]
    fn half_pitch_mix_stays_finite_and_audible() {
        let mut cleaner = VoiceCleaner::new();
        cleaner.set(&VoiceParams {
            mode: VoiceMode::Off,
            pitch_semitones: 5.0,
            pitch_mix: 0.5,
            ..VoiceParams::default()
        });
        let mut input = vec![0.0; 48_000];
        for (index, sample) in input.iter_mut().enumerate() {
            *sample = (std::f32::consts::TAU * 220.0 * index as f32 / 48_000.0).sin() * 0.2;
        }
        let mut output = vec![0.0; input.len()];
        for chunk in input.chunks_exact(256).zip(output.chunks_exact_mut(256)) {
            cleaner.process(chunk.0, chunk.1);
        }
        assert!(output.iter().all(|sample| sample.is_finite()));
        assert!(rms(&output[24_000..]) > 0.02);
    }

    #[test]
    fn microphone_types_have_distinct_starting_points() {
        assert_eq!(MicType::detect("Headphones (A50 Game)"), MicType::Headset);
        assert_eq!(MicType::detect("USB Audio Device"), MicType::Usb);
        assert_eq!(MicType::detect("Lavalier Clip-On"), MicType::Lavalier);
        assert!(
            MicType::Dynamic.preset().target_threshold > MicType::Unknown.preset().target_threshold
        );
        assert!(
            MicType::Condenser.preset().target_threshold
                < MicType::Unknown.preset().target_threshold
        );
    }

    #[test]
    fn light_mode_lowers_noise_and_stays_finite() {
        let n = 48_000;
        let noise = white(n, 0.05, 99);
        let started = std::time::Instant::now();
        let output = render(VoiceMode::Light, 1.0, &noise);
        let elapsed = started.elapsed();
        assert!(output.iter().all(|s| s.is_finite()));
        // Skip the fixed delay and the model's fade-in.
        let in_rms = rms(&noise[n / 2..]);
        let out_rms = rms(&output[n / 2..]);
        assert!(
            out_rms < in_rms * 0.75,
            "light mode noise rms {out_rms} vs {in_rms}"
        );
        // One second of audio should be comfortably faster than real time,
        // even in a debug build. Release builds are far under this.
        assert!(
            elapsed.as_millis() < 1_000,
            "light mode took {elapsed:?} for 1 second of audio"
        );
    }

    #[test]
    fn light_mode_keeps_a_loud_harmonic() {
        let n = 48_000;
        let mut tone = vec![0.0; n];
        for (i, sample) in tone.iter_mut().enumerate() {
            let t = i as f32 / 48_000.0;
            *sample = (2.0 * std::f32::consts::PI * 180.0 * t).sin() * 0.2
                + (2.0 * std::f32::consts::PI * 360.0 * t).sin() * 0.1
                + (2.0 * std::f32::consts::PI * 540.0 * t).sin() * 0.05;
        }
        let output = render(VoiceMode::Light, 1.0, &tone);
        let out_rms = rms(&output[n / 2..]);
        assert!(out_rms > 0.08, "harmonic was crushed to {out_rms}");
    }

    #[test]
    fn strong_and_isolate_produce_finite_audio() {
        let n = FRAME * 8;
        let noise = white(n, 0.04, 3);
        for mode in [VoiceMode::Strong, VoiceMode::Isolate] {
            let output = render(mode, 1.0, &noise);
            assert!(
                output.iter().all(|s| s.is_finite()),
                "{mode:?} produced a non-finite sample"
            );
            assert_eq!(output.len(), noise.len());
        }
    }
}
