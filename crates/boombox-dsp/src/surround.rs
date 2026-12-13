// Copyright (C) 2026 BoomBox contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! 7.1 surround for headphones.
//!
//! Each of the seven speakers of a 7.1 layout is placed around the listener
//! with a simple model of a head (C. P. Brown and R. O. Duda, "A structural
//! model for binaural sound synthesis", 1998):
//!
//! - **Arrival time.** Sound reaches the far ear later, by up to about
//!   0.7 ms for a sound at the side.
//! - **Head shadow.** The head blocks high frequencies on the far side and
//!   slightly boosts them on the near side: a one-pole, one-zero filter per
//!   ear whose treble gain follows the angle to that ear.
//! - **Behind you.** Speakers behind are made a little duller, the cue the
//!   outer ear gives for "behind".
//!
//! No measured head recordings are used, so nothing here needs a licence.
//! Turned off, the eight channels are simply folded down to stereo.

use crate::SAMPLE_RATE;

/// Channels in a 7.1 frame, in Windows' order: front left, front right,
/// centre, LFE, back left, back right, side left, side right.
pub const SURROUND_CHANNELS: usize = 8;

/// Where each channel sits, in degrees: 0 ahead, negative to the left.
/// Front at ±30°, sides at ±100°, backs at ±140° (ITU-R BS.775 style).
const AZIMUTH: [f32; SURROUND_CHANNELS] = [-30.0, 30.0, 0.0, 0.0, -140.0, 140.0, -100.0, 100.0];
const LFE: usize = 3;
/// Level of each channel before placement.
const LEVEL: [f32; SURROUND_CHANNELS] = [1.0, 1.0, 0.707, 0.5, 0.707, 0.707, 0.707, 0.707];
/// Two ears hear every speaker, so the low end adds up: bring it back down
/// to about the level of the plain fold-down.
const OUTPUT_LEVEL: f32 = 0.6;

/// Head radius (m) and the speed of sound (m/s).
const HEAD_RADIUS: f32 = 0.0875;
const SPEED_OF_SOUND: f32 = 343.0;
/// Head shadow: treble gain at the darkest angle, and that angle.
const SHADOW_MIN: f32 = 0.1;
const SHADOW_MIN_ANGLE: f32 = 150.0;
/// "Behind you": treble above this frequency is lowered by up to this much.
const REAR_CORNER_HZ: f32 = 3_000.0;
const REAR_CUT_DB: f32 = -7.0;
const DELAY_LINE: usize = 64;

/// One ear's path from one speaker: a delay, then the head shadow filter.
#[derive(Clone, Copy, Debug)]
struct EarPath {
    delay: f32,
    b0: f32,
    b1: f32,
    a1: f32,
    x1: f32,
    y1: f32,
}

impl EarPath {
    /// `angle` is the angle between the speaker and this ear, 0..=180°.
    fn new(angle: f32, delay: f32) -> Self {
        let alpha = (1.0 + SHADOW_MIN / 2.0) + (1.0 - SHADOW_MIN / 2.0) * (angle / SHADOW_MIN_ANGLE * 180.0).to_radians().cos();
        // H(s) = (alpha s + beta) / (s + beta), beta = 2c/a, by the bilinear transform.
        let beta = 2.0 * SPEED_OF_SOUND / HEAD_RADIUS;
        let k = 2.0 * SAMPLE_RATE;
        Self {
            delay,
            b0: (beta + alpha * k) / (beta + k),
            b1: (beta - alpha * k) / (beta + k),
            a1: (beta - k) / (beta + k),
            x1: 0.0,
            y1: 0.0,
        }
    }

    fn run(&mut self, x: f32) -> f32 {
        let y = self.b0 * x + self.b1 * self.x1 - self.a1 * self.y1;
        self.x1 = x;
        self.y1 = y;
        y
    }
}

#[derive(Clone, Debug)]
struct Speaker {
    level: f32,
    /// Treble kept for a speaker behind (1 in front).
    rear_gain: f32,
    lowpass: f32,
    lowpass_state: f32,
    history: [f32; DELAY_LINE],
    ears: [EarPath; 2],
}

/// Arrival time at an ear, relative to the centre of the head, for a sound
/// at `angle` degrees from that ear (Brown and Duda's spherical head).
fn arrival(angle: f32) -> f32 {
    let a = angle.to_radians();
    let seconds = if a < std::f32::consts::FRAC_PI_2 {
        -HEAD_RADIUS / SPEED_OF_SOUND * a.cos()
    } else {
        HEAD_RADIUS / SPEED_OF_SOUND * (a - std::f32::consts::FRAC_PI_2)
    };
    seconds * SAMPLE_RATE
}

/// Angle in degrees between directions `a` and `b`, 0..=180.
fn between(a: f32, b: f32) -> f32 {
    let d = (a - b).rem_euclid(360.0);
    if d > 180.0 {
        360.0 - d
    } else {
        d
    }
}

impl Speaker {
    fn new(channel: usize) -> Self {
        let azimuth = AZIMUTH[channel];
        let angles = [between(azimuth, -90.0), between(azimuth, 90.0)];
        let times = [arrival(angles[0]), arrival(angles[1])];
        let first = times[0].min(times[1]);
        // 0 at the side, 1 from 45° behind it on (the back speakers).
        let behind = ((azimuth.abs() - 90.0) / 45.0).clamp(0.0, 1.0);
        let rear_gain = 10f32.powf(REAR_CUT_DB * behind / 20.0);
        let lfe = channel == LFE;
        let ears = if lfe {
            // Bass has no direction: the same at both ears, no shadow.
            [EarPath::new(90.0, 0.0), EarPath::new(90.0, 0.0)].map(|mut ear| {
                (ear.b0, ear.b1, ear.a1) = (1.0, 0.0, 0.0);
                ear
            })
        } else {
            [EarPath::new(angles[0], times[0] - first), EarPath::new(angles[1], times[1] - first)]
        };
        Self {
            level: LEVEL[channel],
            rear_gain: if lfe { 1.0 } else { rear_gain },
            lowpass: 1.0 - (-std::f32::consts::TAU * REAR_CORNER_HZ / SAMPLE_RATE).exp(),
            lowpass_state: 0.0,
            history: [0.0; DELAY_LINE],
            ears,
        }
    }
}

/// Turns 7.1 into stereo for headphones.
#[derive(Clone, Debug)]
pub struct SurroundToHeadphones {
    speakers: Vec<Speaker>,
    at: usize,
}

impl Default for SurroundToHeadphones {
    fn default() -> Self {
        Self::new()
    }
}

impl SurroundToHeadphones {
    pub fn new() -> Self {
        Self { speakers: (0..SURROUND_CHANNELS).map(Speaker::new).collect(), at: 0 }
    }

    /// `input` is interleaved 7.1, `output` interleaved stereo with room for
    /// the same number of frames. `spatial` false folds down plainly.
    pub fn process(&mut self, input: &[f32], output: &mut [f32], spatial: bool) {
        let frames = (input.len() / SURROUND_CHANNELS).min(output.len() / 2);
        for frame in 0..frames {
            let samples = &input[frame * SURROUND_CHANNELS..(frame + 1) * SURROUND_CHANNELS];
            let (left, right) = if spatial { self.place(samples) } else { fold_down(samples) };
            output[frame * 2] = left;
            output[frame * 2 + 1] = right;
        }
    }

    fn place(&mut self, samples: &[f32]) -> (f32, f32) {
        let at = self.at;
        let mut ears = [0.0f32; 2];
        for (speaker, &sample) in self.speakers.iter_mut().zip(samples) {
            let x = if sample.is_finite() { sample * speaker.level } else { 0.0 };
            // Behind: keep the lows, lower the treble.
            speaker.lowpass_state += speaker.lowpass * (x - speaker.lowpass_state);
            let shaped = speaker.lowpass_state + speaker.rear_gain * (x - speaker.lowpass_state);
            speaker.history[at] = shaped;
            for (ear, out) in speaker.ears.iter_mut().zip(ears.iter_mut()) {
                // Fractional delay by linear interpolation.
                let whole = ear.delay.floor() as usize;
                let part = ear.delay - whole as f32;
                let newer = speaker.history[(at + DELAY_LINE - whole) % DELAY_LINE];
                let older = speaker.history[(at + DELAY_LINE - whole - 1) % DELAY_LINE];
                *out += ear.run(newer + part * (older - newer));
            }
        }
        self.at = (at + 1) % DELAY_LINE;
        (ears[0] * OUTPUT_LEVEL, ears[1] * OUTPUT_LEVEL)
    }
}

/// The usual fold-down to stereo: centre and surrounds at -3 dB on both
/// sides of their own, LFE at -6 dB to both.
fn fold_down(s: &[f32]) -> (f32, f32) {
    let c = 0.707 * s[2] + 0.5 * s[3];
    (s[0] + c + 0.707 * (s[4] + s[6]), s[1] + c + 0.707 * (s[5] + s[7]))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One second of a tone on `channel` only; returns (left, right).
    fn play(channel: usize, hz: f32) -> (Vec<f32>, Vec<f32>) {
        play_with(channel, |n| 0.5 * (std::f32::consts::TAU * hz * n as f32 / SAMPLE_RATE).sin())
    }

    /// One second of noise on `channel` only, for timing: a tone repeats,
    /// so its delay is ambiguous.
    fn play_noise(channel: usize) -> (Vec<f32>, Vec<f32>) {
        let mut seed = 0x1234_5678u32;
        let noise: Vec<f32> = (0..48_000)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                (seed as f32 / u32::MAX as f32 - 0.5) * 0.5
            })
            .collect();
        play_with(channel, |n| noise[n])
    }

    fn play_with(channel: usize, signal: impl Fn(usize) -> f32) -> (Vec<f32>, Vec<f32>) {
        let frames = 48_000;
        let mut input = vec![0.0; frames * SURROUND_CHANNELS];
        for n in 0..frames {
            input[n * SURROUND_CHANNELS + channel] = signal(n);
        }
        let mut output = vec![0.0; frames * 2];
        SurroundToHeadphones::new().process(&input, &mut output, true);
        let skip = 4_800; // let the filters settle
        let left = output.iter().step_by(2).skip(skip).copied().collect();
        let right = output.iter().skip(1).step_by(2).skip(skip).copied().collect();
        (left, right)
    }

    fn rms(x: &[f32]) -> f32 {
        (x.iter().map(|s| s * s).sum::<f32>() / x.len() as f32).sqrt()
    }

    fn db(a: f32, b: f32) -> f32 {
        20.0 * (a / b).log10()
    }

    /// Delay in samples of `late` behind `early`, by cross-correlation.
    fn lag(early: &[f32], late: &[f32]) -> i32 {
        (-40i32..=40)
            .max_by(|&x, &y| {
                let score = |d: i32| -> f32 {
                    (100..early.len() - 100).map(|n| early[n] * late[(n as i32 + d) as usize]).sum()
                };
                score(x).total_cmp(&score(y))
            })
            .unwrap()
    }

    #[test]
    fn the_centre_is_equal_in_both_ears() {
        let (l, r) = play_noise(2);
        assert!(db(rms(&l), rms(&r)).abs() < 0.1);
        assert_eq!(lag(&l, &r), 0);
    }

    #[test]
    fn a_side_speaker_is_louder_and_earlier_on_its_own_side() {
        let (l, r) = play(6, 3_000.0); // side left
        assert!(db(rms(&l), rms(&r)) > 6.0, "treble shadowed by the head");
        let (l, r) = play_noise(6);
        let lag = lag(&l, &r);
        assert!((20..=40).contains(&lag), "right ear later by about 0.5-0.8 ms, got {lag} samples");
        let (l, r) = play_noise(0); // front left: a smaller difference
        assert!((5..20).contains(&self::lag(&l, &r)));
        let (l, r) = play(7, 3_000.0); // side right
        assert!(db(rms(&r), rms(&l)) > 6.0);
    }

    #[test]
    fn behind_sounds_duller_than_in_front() {
        // Compare treble against bass for the front-left and back-left speakers.
        let brightness = |channel| {
            let (high, _) = play(channel, 8_000.0);
            let (low, _) = play(channel, 300.0);
            db(rms(&high), rms(&low))
        };
        let (back, front) = (brightness(4), brightness(0));
        assert!(back < front - 2.0, "back {back:.1} dB, front {front:.1} dB");
    }

    #[test]
    fn bass_from_the_lfe_is_the_same_in_both_ears() {
        let (l, r) = play(LFE, 60.0);
        assert!(db(rms(&l), rms(&r)).abs() < 0.01);
        assert!(rms(&l) > 0.1);
    }

    #[test]
    fn off_is_a_plain_fold_down() {
        let mut input = vec![0.0; SURROUND_CHANNELS];
        input[0] = 0.5;
        input[6] = 0.2;
        let mut output = [0.0; 2];
        SurroundToHeadphones::new().process(&input, &mut output, false);
        assert!((output[0] - (0.5 + 0.707 * 0.2)).abs() < 1e-6);
        assert_eq!(output[1], 0.0);
    }

    #[test]
    fn full_scale_stays_bounded_and_finite() {
        let frames = 4_800;
        let mut input = vec![1.0; frames * SURROUND_CHANNELS];
        input[5] = f32::NAN;
        let mut output = vec![0.0; frames * 2];
        SurroundToHeadphones::new().process(&input, &mut output, true);
        assert!(output.iter().all(|s| s.is_finite() && s.abs() < 4.0));
    }
}
