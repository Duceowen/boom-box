// Copyright (C) 2026 BoomBox contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Adaptive expander for the isolating microphone modes.
//!
//! A noise model leaves breathing, key clicks and quiet room sound in the
//! signal, because to the model they look a little like speech. This stage
//! learns how loud the person usually is and turns down anything well below
//! that. The threshold follows the voice, so it works for a quiet headset and
//! a loud studio microphone alike, with no level to set by hand.

use crate::{db_to_lin, smooth_coeff};

/// Never learn a speech level below this, so silence cannot drag the
/// threshold down to the noise floor.
const SPEECH_FLOOR: f32 = 0.02;
/// Open when the signal is this fraction of the learned speech level (-17 dB).
const OPEN_RATIO: f32 = 0.14;
/// Close again below this fraction (-21 dB).
const CLOSE_RATIO: f32 = 0.09;

pub struct AdaptiveExpander {
    env: f32,
    speech: f32,
    gain: f32,
    open: bool,
    hold_left: u32,
    hold_samples: u32,
    env_attack: f32,
    env_release: f32,
    speech_rise: f32,
    speech_fall: f32,
    gain_attack: f32,
    gain_release: f32,
}

impl AdaptiveExpander {
    pub fn new(sample_rate: f32) -> Self {
        Self {
            env: 0.0,
            speech: SPEECH_FLOOR,
            gain: 1.0,
            open: true,
            hold_left: 0,
            hold_samples: (0.250 * sample_rate) as u32,
            env_attack: smooth_coeff(0.003, sample_rate),
            env_release: smooth_coeff(0.040, sample_rate),
            speech_rise: smooth_coeff(0.030, sample_rate),
            speech_fall: smooth_coeff(8.0, sample_rate),
            gain_attack: smooth_coeff(0.006, sample_rate),
            gain_release: smooth_coeff(0.200, sample_rate),
        }
    }

    pub fn reset(&mut self) {
        self.env = 0.0;
        self.speech = SPEECH_FLOOR;
        self.gain = 1.0;
        self.open = true;
        self.hold_left = 0;
    }

    /// Gain for one sample. `level` is the absolute value of the cleaned
    /// voice. `strength` is 0 to 1 and sets how deep the cut goes (6 to 16 dB).
    pub fn gain_for(&mut self, level: f32, strength: f32) -> f32 {
        let level = if level.is_finite() { level.abs() } else { 0.0 };
        let coeff = if level > self.env { self.env_attack } else { self.env_release };
        self.env += (level - self.env) * coeff;
        let coeff = if self.env > self.speech { self.speech_rise } else { self.speech_fall };
        self.speech += (self.env - self.speech) * coeff;
        self.speech = self.speech.max(SPEECH_FLOOR);

        if self.env > self.speech * OPEN_RATIO {
            self.open = true;
            self.hold_left = self.hold_samples;
        } else if self.env < self.speech * CLOSE_RATIO {
            if self.hold_left > 0 {
                self.hold_left -= 1;
            } else {
                self.open = false;
            }
        }

        let depth_db = 6.0 + strength.clamp(0.0, 1.0) * 10.0;
        let target = if self.open { 1.0 } else { db_to_lin(-depth_db) };
        let coeff = if target > self.gain { self.gain_attack } else { self.gain_release };
        self.gain += (target - self.gain) * coeff;
        self.gain
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(amp: f32, start: usize, n: usize) -> Vec<f32> {
        (start..start + n)
            .map(|i| amp * (std::f32::consts::TAU * 200.0 * i as f32 / 48_000.0).sin())
            .collect()
    }

    fn rms(xs: &[f32]) -> f32 {
        (xs.iter().map(|s| s * s).sum::<f32>() / xs.len() as f32).sqrt()
    }

    fn run(expander: &mut AdaptiveExpander, input: &[f32]) -> Vec<f32> {
        input.iter().map(|s| s * expander.gain_for(*s, 0.8)).collect()
    }

    #[test]
    fn keeps_a_steady_voice_and_cuts_breathing_level_sound() {
        let mut ex = AdaptiveExpander::new(48_000.0);
        let voice = tone(0.2, 0, 48_000);
        let out = run(&mut ex, &voice);
        assert!(rms(&out[24_000..]) > rms(&voice[24_000..]) * 0.95, "voice was cut");
        // Breathing sits about 22 dB under the voice.
        let breath = tone(0.015, 48_000, 48_000);
        let out = run(&mut ex, &breath);
        assert!(
            rms(&out[36_000..]) < rms(&breath[36_000..]) * 0.35,
            "breathing was not turned down"
        );
    }

    #[test]
    fn opens_quickly_when_speech_returns() {
        let mut ex = AdaptiveExpander::new(48_000.0);
        run(&mut ex, &tone(0.2, 0, 24_000));
        run(&mut ex, &tone(0.015, 24_000, 48_000));
        let back = tone(0.2, 72_000, 9_600);
        let out = run(&mut ex, &back);
        assert!(rms(&out[4_800..]) > rms(&back[4_800..]) * 0.9, "speech stayed muted");
    }

    #[test]
    fn non_finite_input_is_safe() {
        let mut ex = AdaptiveExpander::new(48_000.0);
        assert!(ex.gain_for(f32::NAN, 0.5).is_finite());
        assert!(ex.gain_for(f32::INFINITY, 0.5).is_finite());
    }
}
