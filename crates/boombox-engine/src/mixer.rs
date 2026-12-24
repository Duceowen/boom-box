// Copyright (C) 2026 BoomBox contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Mixes the four channels and the microphone.
//!
//! The audio thread calls [`Mixer::process`] with fixed-size blocks. After the
//! mixer is created, that call does not allocate: scratch buffers are reserved
//! up front, and the equalizer only rewrites a few coefficients when a slider
//! moves.
//!
//! Signal flow for each channel:
//! preview tone (optional) -> auto-level (Game) -> equalizer -> volume -> mute
//! -> background duck (Media and Aux)
//! The headphone bus then multiplies by the master volume and, for Game and
//! Chat, by the balance, adds the master makeup, and passes through the
//! limiter. The stream bus is the same mix without the master volume or makeup.
//! Balance is left off the stream unless the user asks for it.
//!
//! Microphone flow:
//! high-pass (80 Hz, when enabled) -> voice cleaner -> gate -> compressor
//! -> equalizer -> volume -> safety limiter
//!
//! The cleaner is mono. A stereo microphone is averaged first, which matches
//! the mono microphones most people actually use and keeps the heavy model
//! off a second channel.

use boombox_config::Config;
use boombox_dsp::{
    db_to_lin, smooth_coeff, AutoLeveler, Biquad, Compressor, EqSettings, FilterKind, Gate,
    StereoEq, TargetVoiceGate, VoiceCleaner, VoiceParams, SAMPLE_RATE,
};

/// Frames per processing block. 256 frames at 48 kHz is a little over 5 ms.
pub const BLOCK_FRAMES: usize = 256;

/// Makeup on the headphone bus when the master fader is at 100%. About
/// +1.94 dB. The limiter below catches whatever this pushes past the ceiling.
pub const MASTER_MAKEUP: f32 = 1.25;

/// The headphone bus never goes past this, so a boosted mix stays clean.
pub const HEADPHONE_CEILING: f32 = 0.99;

/// How far Media and Aux drop while someone is talking on Chat.
pub const DUCK_DB: f32 = -4.0;

/// A chat level above this counts as talking. About -45 dBFS.
const CHAT_ACTIVE_DB: f32 = -45.0;

#[derive(Clone, Copy, Debug)]
pub struct ChannelDsp {
    pub volume: f32,
    pub muted: bool,
    pub preview: bool,
    pub eq: EqSettings,
    /// Game: slow automatic gain toward a steady loudness.
    pub auto_level: bool,
    /// Media and Aux: duck while Chat is active.
    pub background: bool,
    /// Far-end cleanup before EQ and fader.
    pub cleanup: boombox_config::IncomingCleanupConfig,
}

#[derive(Clone, Copy, Debug)]
pub struct MicDsp {
    pub volume: f32,
    pub muted: bool,
    pub gate: boombox_dsp::GateParams,
    pub voice: VoiceParams,
    pub compressor: boombox_dsp::CompressorParams,
    pub eq: EqSettings,
    pub highpass: bool,
    pub highpass_hz: f32,
    /// Linear gain applied to the raw microphone before everything else.
    pub input_gain: f32,
    pub proximity_boost: bool,
    pub auto_level: bool,
}

/// Numbers the audio thread needs. No strings, so copying it does not allocate.
#[derive(Clone, Copy, Debug)]
pub struct DspParams {
    pub master: f32,
    pub balance: f32,
    pub apply_balance_to_stream: bool,
    pub stream_mix: bool,
    /// Stream mix levels: overall, per channel (0 = left off the stream),
    /// and the microphone (0 = left off).
    pub stream_master: f32,
    pub stream_channels: [f32; 4],
    pub stream_mic: f32,
    pub channels: [ChannelDsp; 4],
    pub mic: MicDsp,
    pub headphones: boombox_dsp::HeadphoneParams,
}

impl DspParams {
    pub fn from_config(config: &Config) -> Self {
        Self::from_config_with_preview(config, [false; 4])
    }

    pub fn from_config_with_preview(config: &Config, preview: [bool; 4]) -> Self {
        let max_volume = if config.allow_volume_over_100 {
            1.5
        } else {
            1.0
        };
        Self {
            master: if config.master_muted {
                0.0
            } else {
                config.master_volume.clamp(0.0, max_volume)
            },
            balance: config.balance.clamp(-1.0, 1.0),
            apply_balance_to_stream: config.apply_balance_to_stream,
            stream_mix: config.stream_mix,
            stream_master: config.stream.master.clamp(0.0, max_volume),
            stream_channels: std::array::from_fn(|index| {
                if config.stream.channels[index] {
                    config.stream.volumes[index].clamp(0.0, max_volume)
                } else {
                    0.0
                }
            }),
            stream_mic: if config.stream.mic {
                config.stream.mic_volume.clamp(0.0, max_volume)
            } else {
                0.0
            },
            channels: std::array::from_fn(|index| ChannelDsp {
                volume: config.channels[index].volume.clamp(0.0, max_volume),
                muted: config.channels[index].muted,
                preview: preview[index],
                eq: config.channels[index].eq,
                auto_level: config.channels[index].auto_level,
                background: config.channels[index].background_mode,
                cleanup: config.channels[index].cleanup,
            }),
            mic: MicDsp {
                volume: config.mic.volume.clamp(0.0, max_volume),
                muted: config.mic.muted,
                gate: config.mic.gate,
                voice: config.mic.voice,
                compressor: config.mic.compressor,
                eq: config.mic.eq,
                highpass: config.mic.highpass,
            highpass_hz: config.mic.highpass_hz,
                input_gain: db_to_lin(config.mic.input_gain_db),
                proximity_boost: config.mic.proximity_boost,
                auto_level: config.mic.auto_level,
            },
            headphones: config.headphones,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct BlockPeaks {
    pub channels: [f32; 4],
    pub mic: f32,
    /// Peak of the microphone before the voice model and the gate.
    pub mic_in: f32,
    pub headphones: f32,
}

struct IncomingChain {
    gate: Gate,
    compressor: Compressor,
    highpass: Biquad,
    lowpass: Biquad,
}

impl IncomingChain {
    fn new() -> Self {
        Self {
            gate: Gate::new(SAMPLE_RATE),
            compressor: Compressor::new(SAMPLE_RATE),
            highpass: Biquad::identity(),
            lowpass: Biquad::identity(),
        }
    }

    fn set(&mut self, params: &boombox_config::IncomingCleanupConfig) {
        self.gate.set(&params.gate, SAMPLE_RATE);
        self.compressor.set(&params.compressor, SAMPLE_RATE);
        self.highpass = if params.highpass {
            Biquad::design(FilterKind::HighPass, 80.0, 0.0, 0.707, SAMPLE_RATE)
        } else {
            Biquad::identity()
        };
        let low = params.lowpass_hz.clamp(1_000.0, 20_000.0);
        self.lowpass = Biquad::design(FilterKind::LowPass, low, 0.0, 0.707, SAMPLE_RATE);
    }

    fn process_pair(&mut self, left: f32, right: f32) -> (f32, f32) {
        let left = self.highpass.process(self.lowpass.process(left));
        let right = self.highpass.process(self.lowpass.process(right));
        let level = left.abs().max(right.abs());
        let gain = self.gate.gain_for(level) * self.compressor.gain_for(level);
        (left * gain, right * gain)
    }
}

struct ChannelStrip {
    eq: StereoEq,
    cleanup: IncomingChain,
    hp_gain: f32,
    stream_gain: f32,
    tone_phase: f32,
}

struct MicChain {
    voice: VoiceCleaner,
    target: TargetVoiceGate,
    gate: Gate,
    compressor: Compressor,
    pregain: PreGain,
    /// Brings the finished voice up to call level.
    level: VoiceLevel,
    /// Evens out the leveled voice, so it can be loud without leaning on the
    /// limiter.
    finish: Compressor,
    /// Keeps the boosted voice from overloading the cleaner on loud words.
    pre_limit: f32,
    eq: StereoEq,
    highpass: boombox_dsp::Biquad,
    highpass2: boombox_dsp::Biquad,
    highpass_on: bool,
    highpass_hz: f32,
    proximity: boombox_dsp::Biquad,
    proximity_on: bool,
    gain: f32,
    /// The microphone's level in the stream mix (smoothed like `gain`).
    stream_gain: f32,
    mono: Vec<f32>,
    targeted: Vec<f32>,
    cleaned: Vec<f32>,
    limiter: boombox_dsp::Limiter,
    /// The same for the copy that goes to the stream, which has its own level.
    stream_limiter: boombox_dsp::Limiter,
    stream_voice: Vec<f32>,
}

/// Brings a quiet microphone up to the level the voice models expect, before
/// they run. A headset that peaks around -40 dBFS looks like noise to a
/// noise model, which then removes the voice along with the room.
///
/// The gain follows how loud the person usually talks, learned slowly over
/// many seconds, and not the loudness of each word. That keeps a whisper quiet
/// and a shout loud. The gain only moves while speech-sized sound is present,
/// so the room is not turned up in the pauses.
struct PreGain {
    env: f32,
    reference: f32,
    gain: f32,
    attack: f32,
    release: f32,
    ref_rise: f32,
    ref_fall: f32,
    up: f32,
    down: f32,
    /// 1 while speech is present, easing to 0 in long pauses so the lift is not
    /// applied to the headset's hiss between words.
    lift_mix: f32,
    quiet_samples: u32,
    quiet_after: u32,
    mix_in: f32,
    mix_out: f32,
}

impl PreGain {
    fn new(sample_rate: f32) -> Self {
        Self {
            env: 0.0,
            reference: 0.0,
            gain: 1.0,
            attack: smooth_coeff(0.005, sample_rate),
            release: smooth_coeff(0.150, sample_rate),
            ref_rise: smooth_coeff(0.400, sample_rate),
            ref_fall: smooth_coeff(20.0, sample_rate),
            up: smooth_coeff(2.000, sample_rate),
            down: smooth_coeff(0.200, sample_rate),
            lift_mix: 1.0,
            quiet_samples: 0,
            quiet_after: (0.25 * sample_rate) as u32,
            mix_in: smooth_coeff(0.005, sample_rate),
            mix_out: smooth_coeff(0.150, sample_rate),
        }
    }

    fn gain_for(&mut self, level: f32) -> f32 {
        let level = if level.is_finite() { level.abs() } else { 0.0 };
        let coeff = if level > self.env { self.attack } else { self.release };
        self.env += (level - self.env) * coeff;
        // Speech-sized sound only. -50 dBFS and below is room and hiss.
        if self.env > 0.003 {
            let coeff = if self.env > self.reference { self.ref_rise } else { self.ref_fall };
            self.reference += (self.env - self.reference) * coeff;
            // Usual speech peaks land near -18 dBFS, with at most +30 dB of lift.
            let desired = (0.12 / self.reference.max(1.0e-4)).clamp(1.0, db_to_lin(30.0));
            let coeff = if desired < self.gain { self.down } else { self.up };
            self.gain += (desired - self.gain) * coeff;
        }
        // A quiet microphone's soft word starts sit under that line too. Once
        // the usual level is known, a sound within 26 dB of it is still speech.
        if self.env > (self.reference * 0.05).clamp(0.000_8, 0.003) && self.reference > 0.0 {
            self.quiet_samples = 0;
        } else {
            self.quiet_samples = self.quiet_samples.saturating_add(1);
        }
        // The learned gain is kept for the next word, but between words it is
        // not applied, so pauses stay as quiet as the raw mic.
        let target = if self.quiet_samples > self.quiet_after { 0.0 } else { 1.0 };
        let coeff = if target > self.lift_mix { self.mix_in } else { self.mix_out };
        self.lift_mix += (target - self.lift_mix) * coeff;
        1.0 + (self.gain - 1.0) * self.lift_mix
    }
}

/// Sets the finished voice at a steady call level, the way a call app's
/// own automatic gain would, so it does not need turning on there.
///
/// The cleaned voice left the chain quiet: the lift in front of the models
/// aims speech peaks near -18 dBFS, and cleaning and the gate take a little
/// more. This learns how loud the person usually talks (slowly, only while
/// they talk) and applies one steady gain, so words are not pumped and a
/// pause does not wind the gain up.
struct VoiceLevel {
    env: f32,
    reference: f32,
    gain: f32,
    attack: f32,
    release: f32,
    ref_rise: f32,
    ref_fall: f32,
    up: f32,
    down: f32,
}

impl VoiceLevel {
    /// Usual speech peaks land near -8 dBFS. `call_compressor` comes after.
    const TARGET: f32 = 0.4;
    /// Below this (-40 dBFS) it is not speech; learn nothing.
    const SPEECH: f32 = 0.01;
    const MAX_DB: f32 = 20.0;

    fn new(sample_rate: f32) -> Self {
        Self {
            env: 0.0,
            reference: 0.0,
            gain: 1.0,
            attack: smooth_coeff(0.005, sample_rate),
            release: smooth_coeff(0.150, sample_rate),
            ref_rise: smooth_coeff(0.400, sample_rate),
            ref_fall: smooth_coeff(20.0, sample_rate),
            up: smooth_coeff(3.0, sample_rate),
            down: smooth_coeff(0.300, sample_rate),
        }
    }

    fn gain_for(&mut self, sample: f32) -> f32 {
        let level = if sample.is_finite() { sample.abs() } else { 0.0 };
        let coeff = if level > self.env { self.attack } else { self.release };
        self.env += (level - self.env) * coeff;
        if self.env > Self::SPEECH {
            let coeff = if self.env > self.reference { self.ref_rise } else { self.ref_fall };
            self.reference += (self.env - self.reference) * coeff;
            let desired = (Self::TARGET / self.reference.max(1.0e-4)).clamp(1.0, db_to_lin(Self::MAX_DB));
            let coeff = if desired < self.gain { self.down } else { self.up };
            self.gain += (desired - self.gain) * coeff;
        }
        self.gain
    }
}

pub struct Mixer {
    strips: [ChannelStrip; 4],
    auto: [AutoLeveler; 4],
    mic: MicChain,
    scratch: Vec<f32>,
    headphone: boombox_dsp::HeadphoneChain,
    gain_coeff: f32,
    tone_incr: f32,
    /// Envelope of the Chat input, so a pause between words does not pump.
    chat_env: f32,
    chat_attack: f32,
    chat_release: f32,
    /// Smoothed background duck gain, shared by Media and Aux.
    duck_gain: f32,
    duck_coeff: f32,
    /// When false, that channel is not summed into the headphone mix. Its
    /// post-fader audio is still written to `channel_out`.
    pub route_main: [bool; 4],
    pub channel_out: [Vec<f32>; 4],
}

impl Mixer {
    pub fn new() -> Self {
        let strip = || ChannelStrip {
            eq: StereoEq::new(SAMPLE_RATE),
            cleanup: IncomingChain::new(),
            hp_gain: 0.0,
            stream_gain: 0.0,
            tone_phase: 0.0,
        };
        let frames = BLOCK_FRAMES;
        Self {
            strips: std::array::from_fn(|_| strip()),
            auto: std::array::from_fn(|_| AutoLeveler::new(SAMPLE_RATE)),
            mic: MicChain {
                voice: VoiceCleaner::new(),
                target: TargetVoiceGate::new(),
                gate: Gate::new(SAMPLE_RATE),
                compressor: Compressor::new(SAMPLE_RATE),
                pregain: PreGain::new(SAMPLE_RATE),
            level: VoiceLevel::new(SAMPLE_RATE),
            finish: call_compressor(),
                pre_limit: 1.0,
                eq: StereoEq::new(SAMPLE_RATE),
                highpass: boombox_dsp::Biquad::identity(),
                highpass2: boombox_dsp::Biquad::identity(),
                highpass_on: false,
        highpass_hz: 0.0,
                proximity: boombox_dsp::Biquad::identity(),
                proximity_on: false,
                gain: 1.0,
                stream_gain: 0.0,
                mono: vec![0.0; frames],
                targeted: vec![0.0; frames],
                cleaned: vec![0.0; frames],
                limiter: boombox_dsp::Limiter::new(SAMPLE_RATE),
                stream_limiter: boombox_dsp::Limiter::new(SAMPLE_RATE),
                stream_voice: Vec::new(),
            },
            scratch: vec![0.0; frames * 2],
            headphone: boombox_dsp::HeadphoneChain::new(SAMPLE_RATE),
            // About 10 ms to glide to a new volume, so a slider does not click.
            gain_coeff: smooth_coeff(0.010, SAMPLE_RATE),
            tone_incr: 2.0 * std::f32::consts::PI * 440.0 / SAMPLE_RATE,
            chat_env: 0.0,
            chat_attack: smooth_coeff(0.005, SAMPLE_RATE),
            chat_release: smooth_coeff(0.300, SAMPLE_RATE),
            duck_gain: 1.0,
            duck_coeff: smooth_coeff(0.030, SAMPLE_RATE),
            route_main: [true; 4],
            channel_out: std::array::from_fn(|_| Vec::new()),
        }
    }

    /// Jump every smoothed gain to its target. The running mixer does not call
    /// this; tests do, so they can check levels without waiting out the fade.
    pub fn set_target_profile(&mut self, profile: &[f32]) {
        self.mic.target.set_profile(profile);
    }

    pub fn start_target_enrollment(&mut self) {
        self.mic.target.start_enrollment();
    }

    pub fn cancel_target_enrollment(&mut self) {
        self.mic.target.cancel_enrollment();
    }

    pub fn target_enrollment_info(&self) -> boombox_dsp::EnrollmentInfo {
        self.mic.target.enrollment_info()
    }

    pub fn take_target_enrollment(&mut self) -> Option<Result<Vec<f32>, String>> {
        self.mic.target.take_enrollment()
    }

    pub fn target_status(&self) -> &str {
        self.mic.target.status()
    }

    /// My voice's live decision, for the match indicator.
    pub fn target_match(&self) -> boombox_dsp::MatchInfo {
        self.mic.target.match_info()
    }

    pub fn snap(&mut self, params: &DspParams) {
        let targets = targets(params);
        for (strip, (hp, stream)) in self.strips.iter_mut().zip(targets) {
            strip.hp_gain = hp;
            strip.stream_gain = stream;
        }
        self.mic.gain = if params.mic.muted {
            0.0
        } else {
            params.mic.volume
        };
        self.mic.stream_gain = if params.mic.muted || !params.stream_mix {
            0.0
        } else {
            params.stream_mic.clamp(0.0, 1.5) * params.stream_master.clamp(0.0, 1.5)
        };
    }

    /// `inputs` is four interleaved stereo buffers, one per channel, all the
    /// same length as `headphones`. `mic` is interleaved stereo too.
    pub fn process(
        &mut self,
        params: &DspParams,
        inputs: [&[f32]; 4],
        mic: &[f32],
        headphones: &mut [f32],
        stream: &mut [f32],
        mic_out: &mut [f32],
    ) -> BlockPeaks {
        let n = headphones.len();
        let ok = inputs.iter().all(|buf| buf.len() == n)
            && mic.len() == n
            && stream.len() == n
            && mic_out.len() == n
            && n % 2 == 0;
        if !ok {
            headphones.fill(0.0);
            stream.fill(0.0);
            mic_out.fill(0.0);
            return BlockPeaks::default();
        }

        let mut peaks = BlockPeaks::default();
        for buffer in &mut self.channel_out {
            if buffer.len() < n {
                buffer.resize(n, 0.0);
            }
        }
        let mut offset = 0;
        while offset < n {
            let frames = ((n - offset) / 2).min(BLOCK_FRAMES);
            let count = frames * 2;
            let chunk_peaks = self.process_chunk(
                params,
                [
                    &inputs[0][offset..offset + count],
                    &inputs[1][offset..offset + count],
                    &inputs[2][offset..offset + count],
                    &inputs[3][offset..offset + count],
                ],
                &mic[offset..offset + count],
                &mut headphones[offset..offset + count],
                &mut stream[offset..offset + count],
                &mut mic_out[offset..offset + count],
                offset,
            );
            for (slot, peak) in peaks.channels.iter_mut().zip(chunk_peaks.channels) {
                *slot = slot.max(peak);
            }
            peaks.mic = peaks.mic.max(chunk_peaks.mic);
            peaks.mic_in = peaks.mic_in.max(chunk_peaks.mic_in);
            peaks.headphones = peaks.headphones.max(chunk_peaks.headphones);
            offset += count;
        }
        peaks
    }

    fn process_chunk(
        &mut self,
        params: &DspParams,
        inputs: [&[f32]; 4],
        mic: &[f32],
        headphones: &mut [f32],
        stream: &mut [f32],
        mic_out: &mut [f32],
        offset: usize,
    ) -> BlockPeaks {
        let frames = headphones.len() / 2;
        headphones.fill(0.0);
        stream.fill(0.0);
        let targets = targets(params);
        let mut peaks = BlockPeaks::default();

        // Chat activity drives the background duck. Listen to the raw input,
        // not the Chat fader, so turning Chat down does not stop the duck.
        // A short attack and a long release keep the music steady through the
        // gaps between words.
        let chat_floor = db_to_lin(CHAT_ACTIVE_DB);
        let mut talking = false;
        for frame in 0..frames {
            let i = frame * 2;
            let level = inputs[1][i].abs().max(inputs[1][i + 1].abs());
            let follow = if level > self.chat_env {
                self.chat_attack
            } else {
                self.chat_release
            };
            self.chat_env += (level - self.chat_env) * follow;
            talking |= self.chat_env > chat_floor;
        }
        let duck_target = if talking && !params.channels[1].muted {
            db_to_lin(DUCK_DB)
        } else {
            1.0
        };
        self.duck_gain +=
            (duck_target - self.duck_gain) * (self.duck_coeff * frames as f32).min(1.0);

        for ch in 0..4 {
            let input = inputs[ch];
            let cleanup = params.channels[ch].cleanup;
            if cleanup.enabled {
                self.strips[ch].cleanup.set(&cleanup);
                for frame in 0..frames {
                    let i = frame * 2;
                    let (left, right) =
                        self.strips[ch]
                            .cleanup
                            .process_pair(input[i], input[i + 1]);
                    self.scratch[i] = left;
                    self.scratch[i + 1] = right;
                }
            } else {
                for frame in 0..frames {
                    let i = frame * 2;
                    self.scratch[i] = input[i];
                    self.scratch[i + 1] = input[i + 1];
                }
            }

            self.strips[ch].eq.set(&params.channels[ch].eq, SAMPLE_RATE);
            self.auto[ch].set_enabled(params.channels[ch].auto_level, SAMPLE_RATE);
            let auto = &mut self.auto[ch];
            let preview = params.channels[ch].preview;
            for frame in 0..frames {
                let i = frame * 2;
                let mut left = self.scratch[i];
                let mut right = self.scratch[i + 1];
                // The leveler sits before the preview tone: a test tone should
                // not teach it that the program is loud.
                let leveler = auto.gain_for(left.abs().max(right.abs()));
                left *= leveler;
                right *= leveler;
                if preview {
                    let tone = self.strips[ch].tone_phase.sin() * 0.2;
                    self.strips[ch].tone_phase += self.tone_incr;
                    if self.strips[ch].tone_phase > std::f32::consts::TAU {
                        self.strips[ch].tone_phase -= std::f32::consts::TAU;
                    }
                    left += tone;
                    right += tone;
                }
                let (left, right) = self.strips[ch].eq.process_pair(left, right);
                self.scratch[i] = left;
                self.scratch[i + 1] = right;
            }

            let (hp_target, stream_target) = targets[ch];
            // Chat carries notification and push-to-talk sounds that are only
            // a few dozen milliseconds long. A volume glide starting from
            // silence would eat that whole sound, so Chat jumps to its level.
            if ch == 1 {
                self.strips[ch].hp_gain = hp_target;
                self.strips[ch].stream_gain = stream_target;
            }
            let duck = if ch >= 2 && params.channels[ch].background {
                self.duck_gain
            } else {
                1.0
            };
            for frame in 0..frames {
                let i = frame * 2;
                let strip = &mut self.strips[ch];
                if ch != 1 {
                    strip.hp_gain += (hp_target - strip.hp_gain) * self.gain_coeff;
                    strip.stream_gain += (stream_target - strip.stream_gain) * self.gain_coeff;
                }
                for side in 0..2 {
                    let sample = self.scratch[i + side];
                    let heard = sample * strip.hp_gain * duck;
                    let sent = sample * strip.stream_gain * duck;
                    self.channel_out[ch][offset + i + side] = heard;
                    if self.route_main[ch] {
                        headphones[i + side] += heard;
                    }
                    stream[i + side] += sent;
                    peaks.channels[ch] = peaks.channels[ch].max(heard.abs());
                }
            }
        }

        // A noise model is running in My Voice, or in Microphone with noise
        // reduction on.
        let cleaning = params.mic.voice.mode == boombox_dsp::VoiceMode::MyVoice
            || params.mic.voice.denoise;
        let gate_params = if cleaning {
            // The model already removes most of the room, so the gate only
            // trims what is left, and holds 200 ms so a word's tail is kept.
            let mut mild = params.mic.gate.mild_with_model();
            mild.hold_ms = mild.hold_ms.max(200.0);
            mild
        } else {
            params.mic.gate
        };
        self.mic.gate.set(&gate_params, SAMPLE_RATE);
        self.mic.compressor.set(&params.mic.compressor, SAMPLE_RATE);
        self.mic.target.set(&params.mic.voice);
        // The voiceprint must be learned from the same cleaned audio My voice
        // will compare it with, whichever mode enrollment was started from.
        let mut cleaner = params.mic.voice;
        if self.mic.target.enrollment_info().active {
            cleaner.mode = boombox_dsp::VoiceMode::MyVoice;
        }
        self.mic.voice.set(&cleaner);
        self.mic.eq.set(&params.mic.eq, SAMPLE_RATE);
        let mic_target = if params.mic.muted {
            0.0
        } else {
            params.mic.volume
        };
        // Not scaled by the mic fader: that one sets what the call hears.
        let mic_stream_target = if params.mic.muted || !params.stream_mix {
            0.0
        } else {
            params.stream_mic.clamp(0.0, 1.5) * params.stream_master.clamp(0.0, 1.5)
        };
        if params.mic.highpass != self.mic.highpass_on
            || (params.mic.highpass && (params.mic.highpass_hz - self.mic.highpass_hz).abs() > 0.5)
        {
            self.mic.highpass_on = params.mic.highpass;
            self.mic.highpass_hz = params.mic.highpass_hz;
            // Fans, PC hum and desk rumble sit at 100-300 Hz in the measured
            // recordings. Two stages at 130 Hz (24 dB per octave) take most of it
            // out and leave the voice's body and clarity.
            let stage = || {
                if params.mic.highpass {
                    boombox_dsp::Biquad::design(
                        boombox_dsp::FilterKind::HighPass,
                        params.mic.highpass_hz.clamp(40.0, 250.0),
                        0.0,
                        0.707,
                        SAMPLE_RATE,
                    )
                } else {
                    boombox_dsp::Biquad::identity()
                }
            };
            self.mic.highpass = stage();
            self.mic.highpass2 = stage();
        }

        if params.mic.proximity_boost != self.mic.proximity_on {
            self.mic.proximity_on = params.mic.proximity_boost;
            self.mic.proximity = if params.mic.proximity_boost {
                boombox_dsp::Biquad::design(
                    boombox_dsp::FilterKind::LowShelf,
                    120.0,
                    3.0,
                    0.707,
                    SAMPLE_RATE,
                )
            } else {
                boombox_dsp::Biquad::identity()
            };
        }
        for frame in 0..frames {
            let i = frame * 2;
            // Mono sum. See the module note.
            let mono = 0.5 * (mic[i] + mic[i + 1]);
            let raw = self.mic.proximity.process(self.mic.highpass2.process(self.mic.highpass.process(mono)))
                * params.mic.input_gain;
            peaks.mic_in = peaks.mic_in.max(raw.abs());
            // A quiet microphone is lifted before a model runs. Without a
            // model it is left untouched unless auto-level is on.
            let lift = if cleaning || params.mic.auto_level {
                self.mic.pregain.gain_for(raw.abs())
            } else {
                1.0
            };
            let boosted = raw * lift;
            let need = (0.35 / boosted.abs().max(1e-6)).min(1.0);
            self.mic.pre_limit = if need < self.mic.pre_limit {
                need
            } else {
                self.mic.pre_limit + (1.0 - self.mic.pre_limit) * 0.0005
            };
            self.mic.mono[frame] = boosted * self.mic.pre_limit;
        }
        self.mic.voice.process(
            &self.mic.mono[..frames],
            &mut self.mic.cleaned[..frames],
        );
        // My Voice: turns the microphone down while a different voice is
        // talking. No delay; elsewhere it passes the audio through.
        self.mic
            .target
            .process(&self.mic.cleaned[..frames], &mut self.mic.targeted[..frames]);

        self.mic.stream_voice.resize(frames * 2, 0.0);
        for frame in 0..frames {
            let i = frame * 2;
            let cleaned = self.mic.targeted[frame];
            // With a model on, the gate listens to the cleaned voice so room
            // noise cannot hold it open. Without one it listens to the raw mic.
            let sidechain = if cleaning {
                cleaned.abs()
            } else {
                self.mic.mono[frame].abs()
            };
            let gate = self.mic.gate.gain_for(sidechain);
            // Compressor follows the cleaned voice, not the raw room, so it does
            // not stack a second cut on top of the model.
            // The equalizer comes first: a boomy headset otherwise has its bass
            // working the compressor, and an EQ change would change the call level.
            let (toned, _) = self.mic.eq.process_pair(cleaned, cleaned);
            let comp = self.mic.compressor.gain_for(toned.abs());
            let shaped = toned * gate * comp;
            let level = if cleaning || params.mic.auto_level {
                let level = self.mic.level.gain_for(shaped);
                level * self.mic.finish.gain_for((shaped * level).abs())
            } else {
                1.0
            };
            let (left, right) = (shaped * level, shaped * level);
            self.mic.gain += (mic_target - self.mic.gain) * self.gain_coeff;
            self.mic.stream_gain += (mic_stream_target - self.mic.stream_gain) * self.gain_coeff;
            self.mic.stream_voice[i] = finite(left * self.mic.stream_gain);
            self.mic.stream_voice[i + 1] = finite(right * self.mic.stream_gain);
            mic_out[i] = finite(left * self.mic.gain);
            mic_out[i + 1] = finite(right * self.mic.gain);
        }
        // Turns a peak down 1.5 ms before it arrives. The curve this replaces
        // bent every sample, not only the loud ones: 1 to 4% distortion on
        // ordinary speech at call level.
        self.mic.limiter.process(&mut mic_out[..frames * 2], MIC_CEILING);
        self.mic.stream_limiter.process(&mut self.mic.stream_voice, MIC_CEILING);
        for (mix, voice) in stream.iter_mut().zip(&self.mic.stream_voice) {
            *mix += *voice;
        }
        for sample in mic_out.iter() {
            peaks.mic = peaks.mic.max(sample.abs());
        }

        if !params.stream_mix {
            stream.fill(0.0);
        }
        // Headphones only: headset correction, bass control and crossfeed,
        // then the makeup, then a look-ahead limiter that turns peaks down
        // 1.5 ms before they arrive instead of bending the waveform. The
        // stream bus gets none of it, so a capture hears the plain mix.
        self.headphone.set(&params.headphones, params.master);
        self.headphone.shape(headphones);
        for sample in headphones.iter_mut() {
            *sample *= MASTER_MAKEUP;
        }
        self.headphone.limit(headphones, HEADPHONE_CEILING);
        for sample in headphones.iter_mut() {
            // Backstop only; the limiter has already held the ceiling.
            *sample = soft_limit(*sample, HEADPHONE_CEILING);
            peaks.headphones = peaks.headphones.max(sample.abs());
        }
        for sample in stream.iter_mut() {
            *sample = soft_limit(*sample, HEADPHONE_CEILING);
        }
        peaks
    }
}

impl Default for Mixer {
    fn default() -> Self {
        Self::new()
    }
}

/// Speech straight off the leveler has peaks 18 dB over its average, so it can
/// only be as loud as the peaks allow. Call apps' own gain controls squeeze it
/// too; this is a gentle version of that.
fn call_compressor() -> Compressor {
    let mut compressor = Compressor::new(SAMPLE_RATE);
    compressor.set(
        &boombox_dsp::CompressorParams {
            enabled: true,
            threshold_db: -22.0,
            ratio: 3.0,
            attack_ms: 3.0,
            release_ms: 120.0,
            makeup_db: 10.5,
            knee_db: 8.0,
        },
        SAMPLE_RATE,
    );
    compressor
}

/// The loudest the microphone may get: -1 dBFS.
const MIC_CEILING: f32 = 0.891_250_94;

fn finite(sample: f32) -> f32 {
    if sample.is_finite() { sample } else { 0.0 }
}

/// Linear below the knee, then a curve that approaches `ceiling` and never
/// passes it. The old `clamp` cut the waveform dead, which is audible as a
/// crackle on a loud mix; this rounds the corner and stays under the ceiling.
fn soft_limit(sample: f32, ceiling: f32) -> f32 {
    if !sample.is_finite() {
        return 0.0;
    }
    let knee = ceiling * 0.85;
    let magnitude = sample.abs();
    if magnitude <= knee {
        return sample;
    }
    let over = (magnitude - knee) / (ceiling - knee);
    let shaped = knee + (ceiling - knee) * (over / (1.0 + over));
    sample.signum() * shaped.min(ceiling)
}

fn targets(params: &DspParams) -> [(f32, f32); 4] {
    let (game, chat) = crate::balance_gains(params.balance);
    // The chat mix weighs Chat against everything else: sliding toward
    // Chat turns down Game, Media and Aux together, so a call stays on top.
    let factors = [game, chat, game, game];
    let master = params.master.clamp(0.0, 1.5);
    std::array::from_fn(|index| {
        let channel = &params.channels[index];
        let base = if channel.muted {
            0.0
        } else {
            channel.volume.clamp(0.0, 1.5)
        };
        let hp = base * factors[index] * master;
        // The stream has its own level per channel (0 when the channel is
        // left off the stream), and its own master. Mute still mutes both.
        let send = if channel.muted {
            0.0
        } else {
            params.stream_channels[index].clamp(0.0, 1.5) * params.stream_master.clamp(0.0, 1.5)
        };
        let stream = if params.apply_balance_to_stream {
            send * factors[index]
        } else {
            send
        };
        (hp, stream)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use boombox_config::Config;
    use boombox_dsp::{lin_to_db, CompressorParams, EqSettings, FilterKind, GateParams, VoiceMode};

    fn silence_params() -> DspParams {
        let mut config = Config::default();
        config.master_volume = 1.0;
        for channel in &mut config.channels {
            channel.volume = 1.0;
            channel.eq = EqSettings::flat();
            // Most tests measure the fader, not the leveler.
            channel.auto_level = false;
            channel.background_mode = false;
        }
        config.mic.gate.enabled = false;
        config.mic.voice.mode = VoiceMode::Microphone;
        config.mic.voice.denoise = false;
        config.mic.voice.strength = 0.0;
        config.mic.compressor = CompressorParams {
            enabled: false,
            makeup_db: 0.0,
            ..CompressorParams::default()
        };
        config.mic.eq = EqSettings::bypassed();
        config.mic.highpass = false;
        config.mic.volume = 1.0;
        // These tests check the fader math. The headphone shaping has its
        // own tests in boombox-dsp; here it stays neutral.
        config.headphones = boombox_dsp::HeadphoneParams {
            profile: boombox_dsp::HeadsetProfile::Off,
            bass: boombox_dsp::BassMode::Natural,
            loudness: false,
            crossfeed: boombox_dsp::Crossfeed::Off,
        };
        DspParams::from_config(&config)
    }

    /// Where a headphone sample comes out, after the limiter's look-ahead.
    const LOOK: usize = boombox_dsp::LIMITER_LOOKAHEAD * 2;

    fn constant(value: f32, frames: usize) -> Vec<f32> {
        vec![value; frames * 2]
    }

    fn rms(xs: &[f32]) -> f32 {
        let sum: f32 = xs.iter().map(|s| s * s).sum();
        (sum / xs.len() as f32).sqrt()
    }

    fn run(
        mixer: &mut Mixer,
        params: &DspParams,
        inputs: [&[f32]; 4],
        mic: &[f32],
    ) -> (Vec<f32>, Vec<f32>, Vec<f32>) {
        let n = inputs[0].len();
        let mut headphones = vec![0.0; n];
        let mut stream = vec![0.0; n];
        let mut mic_out = vec![0.0; n];
        mixer.process(
            params,
            inputs,
            mic,
            &mut headphones,
            &mut stream,
            &mut mic_out,
        );
        (headphones, stream, mic_out)
    }

    #[test]
    fn volume_scales_a_channel() {
        let mut mixer = Mixer::new();
        let mut params = silence_params();
        params.channels[0].volume = 0.5;
        mixer.snap(&params);
        let game = constant(0.4, BLOCK_FRAMES);
        let zero = constant(0.0, BLOCK_FRAMES);
        let (hp, _, _) = run(&mut mixer, &params, [&game, &zero, &zero, &zero], &zero);
        let tail = &hp[hp.len() / 2..];
        // 0.4 x 0.5 fader x 1.25 master makeup.
        assert!((rms(tail) - 0.25).abs() < 0.01, "rms {}", rms(tail));
    }

    #[test]
    fn the_stream_carries_only_the_sources_put_on_it() {
        let mut mixer = Mixer::new();
        let mut config = Config::default();
        config.stream.channels = [true, false, false, false];
        let mut params = silence_params();
        params.stream_channels = DspParams::from_config(&config).stream_channels;
        mixer.snap(&params);
        let game = constant(0.2, BLOCK_FRAMES);
        let music = constant(0.3, BLOCK_FRAMES);
        let zero = constant(0.0, BLOCK_FRAMES);
        let (hp, stream, _) = run(&mut mixer, &params, [&game, &zero, &music, &zero], &zero);
        // You hear both; the stream hears the game and not the music.
        assert!(rms(&hp[LOOK..]) > 0.5, "headphones rms {}", rms(&hp[LOOK..]));
        assert!((rms(&stream) - 0.2).abs() < 0.01, "stream rms {}", rms(&stream));
    }

    #[test]
    fn stream_levels_are_separate_from_what_you_hear() {
        let mut mixer = Mixer::new();
        let mut params = silence_params();
        params.channels[0].volume = 0.25;
        params.stream_channels = [1.0, 0.0, 0.0, 0.0];
        params.stream_master = 0.5;
        mixer.snap(&params);
        let game = constant(0.4, BLOCK_FRAMES);
        let zero = constant(0.0, BLOCK_FRAMES);
        let (hp, stream, _) = run(&mut mixer, &params, [&game, &zero, &zero, &zero], &zero);
        // 0.4 x 0.25 x 1.25 makeup in the headphones; 0.4 x 1.0 x 0.5 on stream.
        assert!((rms(&hp[LOOK..]) - 0.125).abs() < 0.01, "headphones rms {}", rms(&hp[LOOK..]));
        assert!((rms(&stream) - 0.2).abs() < 0.01, "stream rms {}", rms(&stream));
        // Mute takes a channel off both.
        params.channels[0].muted = true;
        mixer.snap(&params);
        let (_, stream, _) = run(&mut mixer, &params, [&game, &zero, &zero, &zero], &zero);
        assert!(rms(&stream) < 0.001, "muted stream rms {}", rms(&stream));
    }

    #[test]
    fn the_microphone_goes_on_stream_only_when_chosen() {
        let frames = BLOCK_FRAMES * 4;
        let mut voice = vec![0.0; frames * 2];
        for frame in 0..frames {
            let t = frame as f32 / SAMPLE_RATE;
            let tone = (2.0 * std::f32::consts::PI * 300.0 * t).sin() * 0.1;
            voice[frame * 2] = tone;
            voice[frame * 2 + 1] = tone;
        }
        let zero = vec![0.0; frames * 2];

        let mut mixer = Mixer::new();
        let mut params = silence_params();
        params.stream_channels = [0.0; 4];
        params.stream_mic = 1.0;
        mixer.snap(&params);
        let (_, stream, mic_out) = run(&mut mixer, &params, [&zero, &zero, &zero, &zero], &voice);
        let half = stream.len() / 2;
        let (on, sent) = (rms(&stream[half..]), rms(&mic_out[half..]));
        assert!(sent > 0.01, "mic out rms {sent}");
        assert!((on - sent).abs() < sent * 0.1, "stream {on} vs mic {sent}");

        let mut mixer = Mixer::new();
        params.stream_mic = 0.0;
        mixer.snap(&params);
        let (_, stream, _) = run(&mut mixer, &params, [&zero, &zero, &zero, &zero], &voice);
        assert!(rms(&stream[half..]) < 0.0001, "mic leaked onto the stream");
    }

    #[test]
    fn chat_side_turns_down_every_other_channel() {
        let mut params = silence_params();
        params.balance = 0.5;
        let t = targets(&params);
        assert!((t[1].0 - 1.0).abs() < 1e-6);
        for index in [0, 2, 3] {
            assert!((t[index].0 - 0.5).abs() < 1e-6, "channel {index}: {}", t[index].0);
        }
        params.balance = -0.5;
        let t = targets(&params);
        assert!((t[1].0 - 0.5).abs() < 1e-6);
        for index in [0, 2, 3] {
            assert!((t[index].0 - 1.0).abs() < 1e-6);
        }
    }

    #[test]
    fn full_game_balance_silences_chat_in_headphones_and_stream() {
        let mut mixer = Mixer::new();
        let mut params = silence_params();
        params.balance = -1.0;
        params.apply_balance_to_stream = false;
        mixer.snap(&params);
        let chat = constant(0.3, BLOCK_FRAMES);
        let game = constant(0.2, BLOCK_FRAMES);
        let zero = constant(0.0, BLOCK_FRAMES);
        let (hp, stream, _) = run(&mut mixer, &params, [&game, &chat, &zero, &zero], &zero);
        // Headphones get the 1.25 master makeup. The stream does not.
        let heard = &hp[LOOK..];
        assert!((rms(heard) - 0.25).abs() < 0.01, "headphones rms {}", rms(heard));
        assert!(
            (rms(&stream) - 0.2).abs() < 0.01,
            "stream rms {}",
            rms(&stream)
        );
    }

    #[test]
    fn equalizer_boost_matches_the_filter_curve() {
        let mut mixer = Mixer::new();
        let mut params = silence_params();
        params.channels[2].eq.bands[4].kind = FilterKind::Peak;
        params.channels[2].eq.bands[4].frequency_hz = 1_000.0;
        params.channels[2].eq.bands[4].gain_db = 6.0;
        params.channels[2].eq.bands[4].q = 1.0;
        params.channels[2].eq.bands[4].enabled = true;
        mixer.snap(&params);

        let frames = BLOCK_FRAMES * 8;
        let mut media = vec![0.0; frames * 2];
        for frame in 0..frames {
            let t = frame as f32 / SAMPLE_RATE;
            let sample = (2.0 * std::f32::consts::PI * 1_000.0 * t).sin() * 0.2;
            media[frame * 2] = sample;
            media[frame * 2 + 1] = sample;
        }
        let zero = vec![0.0; frames * 2];
        let (hp, _, _) = run(&mut mixer, &params, [&zero, &zero, &media, &zero], &zero);
        let measured = lin_to_db(rms(&hp[frames..]) / rms(&media[frames..]));
        // The filter is +6 dB; the headphone bus adds the 1.25 master makeup.
        let expected = 6.0 + lin_to_db(MASTER_MAKEUP);
        assert!(
            (measured - expected).abs() < 0.4,
            "expected about {expected} dB, measured {measured}"
        );
    }

    #[test]
    fn gate_mutes_a_quiet_microphone() {
        let mut mixer = Mixer::new();
        let mut params = silence_params();
        params.mic.gate = GateParams {
            enabled: true,
            threshold_db: -20.0,
            range_db: -40.0,
            attack_ms: 0.0,
            hold_ms: 0.0,
            release_ms: 0.0,
            hysteresis_db: 4.0,
        };
        mixer.snap(&params);
        let frames = BLOCK_FRAMES * 4;
        let quiet = constant(0.001, frames);
        let zero = constant(0.0, frames);
        let (_, _, mic_out) = run(&mut mixer, &params, [&zero, &zero, &zero, &zero], &quiet);
        assert!(
            rms(&mic_out[mic_out.len() / 2..]) < 0.0001,
            "quiet mic leaked"
        );
    }

    #[test]
    fn a_loud_mic_stays_under_full_scale_and_a_quiet_tone_survives() {
        let mut mixer = Mixer::new();
        let mut params = silence_params();
        params.mic.highpass = true;
        mixer.snap(&params);
        let frames = BLOCK_FRAMES * 8;
        let mut loud = vec![0.0; frames * 2];
        let mut quiet = vec![0.0; frames * 2];
        for frame in 0..frames {
            let t = frame as f32 / SAMPLE_RATE;
            let tone = (2.0 * std::f32::consts::PI * 200.0 * t).sin();
            loud[frame * 2] = tone * 1.8;
            loud[frame * 2 + 1] = tone * 1.8;
            quiet[frame * 2] = tone * 0.05;
            quiet[frame * 2 + 1] = tone * 0.05;
        }
        let zero = vec![0.0; frames * 2];
        let (_, _, loud_out) = run(&mut mixer, &params, [&zero, &zero, &zero, &zero], &loud);
        assert!(
            loud_out
                .iter()
                .all(|sample| sample.is_finite() && sample.abs() <= 1.0),
            "loud mic left full scale"
        );
        let mut mixer = Mixer::new();
        mixer.snap(&params);
        let (_, _, quiet_out) = run(&mut mixer, &params, [&zero, &zero, &zero, &zero], &quiet);
        let tail = &quiet_out[quiet_out.len() / 2..];
        let level = rms(tail);
        assert!(
            level > 0.02 && level < 0.08,
            "quiet 200 Hz tone was crushed or boosted: {level}"
        );
    }

    #[test]
    fn chat_passes_a_short_burst_without_fading_in() {
        let mut mixer = Mixer::new();
        let params = silence_params();
        let frames = BLOCK_FRAMES;
        let mut chat = vec![0.5f32; frames * 2];
        // A push-to-talk blip is shorter than the old 10 ms glide.
        for sample in chat.iter_mut().skip(80) {
            *sample = 0.0;
        }
        let zero = vec![0.0f32; frames * 2];
        let (hp, _, _) = run(&mut mixer, &params, [&zero, &chat, &zero, &zero], &zero);
        // 0.5 x 1.25 master makeup.
        assert!(
            hp[LOOK] > 0.55 && hp[LOOK + 10] > 0.55,
            "chat fade ate the burst: first={}, tenth={}",
            hp[LOOK],
            hp[LOOK + 10]
        );
        assert!(
            hp.iter().all(|sample| sample.abs() <= 0.65),
            "chat burst was amplified"
        );
        let mut game_mixer = Mixer::new();
        let game = vec![0.5f32; frames * 2];
        let (game_hp, _, _) = run(
            &mut game_mixer,
            &params,
            [&game, &zero, &zero, &zero],
            &zero,
        );
        assert!(
            game_hp[LOOK] < 0.05,
            "game still glides, but the first sample was {}",
            game_hp[LOOK]
        );
    }

    #[test]
    fn master_makeup_is_1_25_at_full_and_the_limiter_holds_the_ceiling() {
        let mut mixer = Mixer::new();
        let params = silence_params();
        mixer.snap(&params);
        let zero = constant(0.0, BLOCK_FRAMES);

        // A comfortable signal is 1.25x louder, not distorted.
        let normal = constant(0.4, BLOCK_FRAMES);
        let (hp, _, _) = run(&mut mixer, &params, [&normal, &zero, &zero, &zero], &zero);
        assert!(
            (rms(&hp[hp.len() / 2..]) - 0.5).abs() < 0.01,
            "makeup rms {}",
            rms(&hp[hp.len() / 2..])
        );

        // A hot signal bends into the ceiling instead of clipping.
        let mut hot_mixer = Mixer::new();
        hot_mixer.snap(&params);
        let hot = constant(0.9, BLOCK_FRAMES);
        let (hp, _, _) = run(&mut hot_mixer, &params, [&hot, &zero, &zero, &zero], &zero);
        assert!(
            hp.iter().all(|sample| sample.abs() <= HEADPHONE_CEILING),
            "limiter let a sample past the ceiling"
        );
        assert!(
            rms(&hp[hp.len() / 2..]) > 0.9,
            "limiter cut too deep: {}",
            rms(&hp[hp.len() / 2..])
        );
    }

    #[test]
    fn master_mute_silences_the_headphones() {
        let mut mixer = Mixer::new();
        let mut config = Config::default();
        config.master_muted = true;
        let params = DspParams::from_config(&config);
        mixer.snap(&params);
        let game = constant(0.4, BLOCK_FRAMES);
        let zero = constant(0.0, BLOCK_FRAMES);
        let (hp, _, _) = run(&mut mixer, &params, [&game, &zero, &zero, &zero], &zero);
        assert!(rms(&hp) < 1.0e-6, "master mute leaked {}", rms(&hp));
    }

    #[test]
    fn auto_level_lifts_a_quiet_game() {
        let frames = BLOCK_FRAMES;
        let quiet = constant(0.05, frames);
        let zero = constant(0.0, frames);

        let mut plain = Mixer::new();
        let params = silence_params();
        plain.snap(&params);
        let mut plain_rms = 0.0;
        for _ in 0..1_000 {
            let (hp, _, _) = run(&mut plain, &params, [&quiet, &zero, &zero, &zero], &zero);
            plain_rms = rms(&hp);
        }

        let mut leveled = Mixer::new();
        let mut params = silence_params();
        params.channels[0].auto_level = true;
        leveled.snap(&params);
        let mut leveled_rms = 0.0;
        for _ in 0..1_000 {
            let (hp, _, _) = run(&mut leveled, &params, [&quiet, &zero, &zero, &zero], &zero);
            leveled_rms = rms(&hp);
        }
        assert!(
            leveled_rms > plain_rms * 1.8,
            "leveler did not lift the game: plain {plain_rms}, leveled {leveled_rms}"
        );
        assert!(leveled_rms < 0.5, "leveler overshot: {leveled_rms}");
    }

    #[test]
    fn background_mode_ducks_media_and_never_chat() {
        let frames = BLOCK_FRAMES;
        let media = constant(0.2, frames);
        let chat = constant(0.2, frames);
        let zero = constant(0.0, frames);

        let mut dry = Mixer::new();
        let params = silence_params();
        dry.snap(&params);
        let (dry_hp, _, _) = run(&mut dry, &params, [&zero, &chat, &media, &zero], &zero);
        let dry_media = rms(&dry_hp);

        let mut ducked = Mixer::new();
        let mut params = silence_params();
        params.channels[2].background = true;
        ducked.snap(&params);
        let mut hp = Vec::new();
        for _ in 0..40 {
            let (block, _, _) = run(&mut ducked, &params, [&zero, &chat, &media, &zero], &zero);
            hp = block;
        }
        // Chat alone at 0.2 x 1.25; media is ducked by 4 dB. The two add.
        let expected_chat = 0.25;
        let expected_media = 0.25 * db_to_lin(DUCK_DB);
        let total = rms(&hp);
        assert!(
            (total - (expected_chat + expected_media)).abs() < 0.05,
            "ducked mix rms {total}, dry {dry_media}"
        );

        // Media without Background Mode is left alone.
        let mut plain = Mixer::new();
        let params = silence_params();
        plain.snap(&params);
        let mut hp = Vec::new();
        for _ in 0..40 {
            let (block, _, _) = run(&mut plain, &params, [&zero, &chat, &media, &zero], &zero);
            hp = block;
        }
        assert!(
            rms(&hp) > 0.45,
            "media was ducked with Background Mode off: {}",
            rms(&hp)
        );
    }
}

#[cfg(test)]
mod pregain_tests {
    use super::*;

    fn tone(amp: f32, n: usize) -> Vec<f32> {
        (0..n)
            .map(|i| amp * (std::f32::consts::TAU * 200.0 * i as f32 / SAMPLE_RATE).sin())
            .collect()
    }

    fn settle(pre: &mut PreGain, amp: f32, seconds: usize) -> f32 {
        let mut last = 1.0;
        for s in tone(amp, 48_000 * seconds) {
            last = pre.gain_for(s);
        }
        last
    }

    #[test]
    fn a_quiet_voice_is_lifted_and_room_noise_is_not() {
        let mut pre = PreGain::new(SAMPLE_RATE);
        let last = settle(&mut pre, 0.012, 8);
        assert!(last > 6.0, "quiet voice only lifted {last}x");
        let mut quiet = PreGain::new(SAMPLE_RATE);
        let gain = settle(&mut quiet, 0.0008, 2);
        assert!((gain - 1.0).abs() < 0.01, "room noise was lifted {gain}x");
    }

    #[test]
    fn a_loud_voice_is_left_alone() {
        let mut pre = PreGain::new(SAMPLE_RATE);
        let last = settle(&mut pre, 0.4, 2);
        assert!((last - 1.0).abs() < 0.01, "loud voice was changed to {last}x");
    }

    #[test]
    fn the_finished_voice_is_brought_to_call_level() {
        let mut level = VoiceLevel::new(SAMPLE_RATE);
        for s in tone(0.05, 48_000 * 10) {
            level.gain_for(s);
        }
        let peak = tone(0.05, 4_800).iter().fold(0.0f32, |m, s| m.max(s.abs())) * level.gain_for(0.05);
        assert!((peak - VoiceLevel::TARGET).abs() < 0.03, "quiet voice reached {peak}");
        // A pause holds the gain; hiss does not wind it up.
        let held = level.gain;
        for s in tone(0.002, 48_000 * 5) {
            level.gain_for(s);
        }
        assert!((level.gain - held).abs() < 0.01 * held, "{} -> {}", held, level.gain);
        // A voice already loud is left alone.
        let mut loud = VoiceLevel::new(SAMPLE_RATE);
        for s in tone(0.5, 48_000 * 3) {
            loud.gain_for(s);
        }
        assert!((loud.gain - 1.0).abs() < 0.01);
    }

    #[test]
    fn the_call_compressor_lifts_speech_more_than_its_peaks() {
        let gain = |level: f32| {
            let mut finish = call_compressor();
            (0..48_000).fold(1.0, |_, _| finish.gain_for(level))
        };
        let (soft, loud) = (boombox_dsp::lin_to_db(gain(0.03)), boombox_dsp::lin_to_db(gain(0.4)));
        assert!(soft > 9.0, "soft speech got {soft} dB");
        assert!(loud < soft - 6.0, "peaks got {loud} dB, soft speech {soft} dB");
    }

    #[test]
    fn a_whisper_stays_quieter_than_normal_speech() {
        let mut pre = PreGain::new(SAMPLE_RATE);
        let normal = settle(&mut pre, 0.012, 8);
        // A whisper about 14 dB under speech. The lift must not chase it.
        let whisper = settle(&mut pre, 0.0024, 3);
        assert!(whisper < normal * 1.3, "whisper was lifted from {normal}x to {whisper}x");
    }
}
