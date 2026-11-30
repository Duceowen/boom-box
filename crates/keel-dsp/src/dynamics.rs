// Copyright (C) 2026 Boom-Box contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Noise gate, compressor, and the channel auto-leveler.
//!
//! The gate and compressor follow the loudness of the signal with a fast
//! envelope, then move a gain toward a target. The gate closes when the signal
//! is quieter than a threshold. The compressor turns the signal down once it
//! passes a threshold, by an amount set by the ratio.
//!
//! The auto-leveler is the slow one. It looks at the average level over a few
//! tens of milliseconds and nudges the whole program toward a comfortable
//! loudness, so a game's quiet dialogue and its loud explosions end up closer
//! together. It is meant for a channel, not a voice.

use serde::{Deserialize, Serialize};

use crate::{db_to_lin, lin_to_db, smooth_coeff};

fn default_hold_ms() -> f32 {
    150.0
}

fn default_hysteresis_db() -> f32 {
    8.0
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GateParams {
    pub enabled: bool,
    /// Level where the gate opens, in decibels full scale.
    pub threshold_db: f32,
    /// How far a closed gate ducks. -20 leaves the sound audible. -80 is a mute.
    pub range_db: f32,
    pub attack_ms: f32,
    /// Stay open this long after the signal drops, so a word does not get chopped.
    #[serde(default = "default_hold_ms")]
    pub hold_ms: f32,
    pub release_ms: f32,
    /// Close this many decibels below the open threshold, so the gate does not chatter.
    #[serde(default = "default_hysteresis_db")]
    pub hysteresis_db: f32,
}

impl Default for GateParams {
    fn default() -> Self {
        Self {
            // Off. A voice model is already doing the cleanup, and an aggressive
            // gate on top of it was silencing the person.
            enabled: false,
            threshold_db: -56.0,
            range_db: -20.0,
            attack_ms: 5.0,
            hold_ms: 150.0,
            release_ms: 200.0,
            hysteresis_db: 8.0,
        }
    }
}

impl GateParams {
    /// A noise model and a deep gate together mute the voice. Keep the floor mild.
    pub fn mild_with_model(self) -> Self {
        let mut params = self;
        if params.range_db < -20.0 {
            params.range_db = -20.0;
        }
        params
    }

    /// The first Windows build shipped this preset, and it muted speech.
    pub fn is_legacy_mute(self) -> bool {
        self.enabled
            && (self.threshold_db + 42.0).abs() < 0.6
            && self.range_db <= -70.0
            && (self.attack_ms - 4.0).abs() < 0.6
            && (self.release_ms - 80.0).abs() < 0.6
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CompressorParams {
    pub enabled: bool,
    pub threshold_db: f32,
    /// Output growth per unit of input growth above the threshold. 4 means 4:1.
    pub ratio: f32,
    pub attack_ms: f32,
    pub release_ms: f32,
    pub makeup_db: f32,
    /// Soft-knee width in decibels. Zero is a hard knee.
    #[serde(default = "default_knee_db")]
    pub knee_db: f32,
}

fn default_knee_db() -> f32 {
    8.0
}

impl Default for CompressorParams {
    fn default() -> Self {
        Self {
            enabled: true,
            threshold_db: -20.0,
            ratio: 2.0,
            attack_ms: 15.0,
            release_ms: 220.0,
            makeup_db: 0.0,
            knee_db: 8.0,
        }
    }
}

impl CompressorParams {
    pub fn clean() -> Self {
        Self::default()
    }

    pub fn broadcast() -> Self {
        Self {
            enabled: true,
            threshold_db: -16.0,
            ratio: 3.0,
            attack_ms: 12.0,
            release_ms: 180.0,
            makeup_db: 1.0,
            knee_db: 6.0,
        }
    }

    pub fn off() -> Self {
        Self {
            enabled: false,
            ..Self::default()
        }
    }

    /// The 0.1.0 compressor: fast, 3:1, with makeup. It pumped against the voice model.
    pub fn is_legacy_harsh(self) -> bool {
        self.enabled
            && (self.ratio - 3.0).abs() < 0.05
            && (self.attack_ms - 8.0).abs() < 0.6
            && (self.release_ms - 120.0).abs() < 0.6
            && (self.makeup_db - 2.0).abs() < 0.2
            && (self.threshold_db + 18.0).abs() < 0.6
    }
}

pub struct Gate {
    env: f32,
    gain: f32,
    open: bool,
    hold_left: u32,
    enabled: bool,
    threshold: f32,
    close_at: f32,
    closed_gain: f32,
    attack: f32,
    release: f32,
    env_attack: f32,
    env_release: f32,
    hold_samples: u32,
}

impl Gate {
    pub fn new(sample_rate: f32) -> Self {
        let mut gate = Self {
            env: 0.0,
            gain: 1.0,
            open: false,
            hold_left: 0,
            enabled: false,
            threshold: 0.01,
            close_at: 0.007,
            closed_gain: db_to_lin(-20.0),
            attack: 1.0,
            release: 1.0,
            env_attack: 1.0,
            env_release: 1.0,
            hold_samples: 0,
        };
        gate.set(&GateParams::default(), sample_rate);
        gate
    }

    pub fn set(&mut self, params: &GateParams, sample_rate: f32) {
        self.enabled = params.enabled;
        let threshold_db = params.threshold_db.clamp(-80.0, 0.0);
        self.threshold = db_to_lin(threshold_db);
        let hysteresis = params.hysteresis_db.clamp(1.0, 24.0);
        self.close_at = db_to_lin(threshold_db - hysteresis);
        // A floor, not a mute. -20 dB is the gentle default.
        self.closed_gain = db_to_lin(params.range_db.clamp(-40.0, 0.0));
        self.attack = smooth_coeff(params.attack_ms.max(0.0) / 1_000.0, sample_rate);
        self.release = smooth_coeff(params.release_ms.max(0.0) / 1_000.0, sample_rate);
        // Follow the speech envelope, not each cycle of the waveform.
        self.env_attack = smooth_coeff(0.001, sample_rate);
        self.env_release = smooth_coeff(0.030, sample_rate);
        self.hold_samples = ((params.hold_ms.max(0.0) / 1_000.0) * sample_rate) as u32;
    }

    /// Update the envelope from a detector level (absolute sample value, or the
    /// louder of the two stereo channels) and return the gain to apply.
    ///
    /// Pass the microphone level from *before* a noise model. The model already
    /// turns the room down; keying the gate from its output closes on the voice.
    pub fn gain_for(&mut self, detector: f32) -> f32 {
        if !self.enabled {
            self.gain = 1.0;
            return 1.0;
        }
        let level = detector.abs();
        let follow = if level > self.env {
            self.env_attack
        } else {
            self.env_release
        };
        self.env += (level - self.env) * follow;
        if self.env >= self.threshold {
            self.open = true;
            self.hold_left = self.hold_samples;
        } else if self.open {
            if self.env >= self.close_at {
                self.hold_left = self.hold_samples;
            } else if self.hold_left > 0 {
                self.hold_left -= 1;
            } else {
                self.open = false;
            }
        }
        let target = if self.open { 1.0 } else { self.closed_gain };
        let coeff = if target > self.gain {
            self.attack
        } else {
            self.release
        };
        self.gain += (target - self.gain) * coeff;
        self.gain
    }
}

pub struct Compressor {
    env: f32,
    gain: f32,
    enabled: bool,
    threshold_db: f32,
    ratio: f32,
    makeup: f32,
    knee_db: f32,
    attack: f32,
    release: f32,
    env_attack: f32,
    env_release: f32,
}

impl Compressor {
    pub fn new(sample_rate: f32) -> Self {
        let mut comp = Self {
            env: 0.0,
            gain: 1.0,
            enabled: false,
            threshold_db: -18.0,
            ratio: 3.0,
            makeup: 1.0,
            knee_db: 8.0,
            attack: 1.0,
            release: 1.0,
            env_attack: 1.0,
            env_release: 1.0,
        };
        comp.set(&CompressorParams::default(), sample_rate);
        comp
    }

    pub fn set(&mut self, params: &CompressorParams, sample_rate: f32) {
        self.enabled = params.enabled;
        self.threshold_db = params.threshold_db.clamp(-60.0, 0.0);
        self.ratio = params.ratio.clamp(1.0, 20.0);
        self.makeup = db_to_lin(params.makeup_db.clamp(0.0, 12.0));
        self.knee_db = params.knee_db.clamp(0.0, 24.0);
        self.attack = smooth_coeff(params.attack_ms.max(0.0) / 1_000.0, sample_rate);
        self.release = smooth_coeff(params.release_ms.max(0.0) / 1_000.0, sample_rate);
        self.env_attack = smooth_coeff(0.001, sample_rate);
        self.env_release = smooth_coeff(0.04, sample_rate);
    }

    pub fn gain_for(&mut self, detector: f32) -> f32 {
        if !self.enabled {
            return 1.0;
        }
        let level = detector.abs();
        let coeff = if level > self.env {
            self.env_attack
        } else {
            self.env_release
        };
        self.env += (level - self.env) * coeff;
        let over = lin_to_db(self.env) - self.threshold_db;
        let slope = 1.0 - 1.0 / self.ratio;
        let half = self.knee_db * 0.5;
        let reduction_db = if self.knee_db > 0.0 && over > -half && over < half {
            let x = over + half;
            (x * x) / (2.0 * self.knee_db) * slope
        } else if over > 0.0 {
            over * slope
        } else {
            0.0
        };
        let target = db_to_lin(-reduction_db) * self.makeup;
        let coeff = if target < self.gain {
            self.attack
        } else {
            self.release
        };
        self.gain += (target - self.gain) * coeff;
        self.gain
    }
}

/// Slow automatic gain for a whole program, not a voice.
///
/// The detector is an RMS window, not a peak follower, so a single explosion
/// does not pull the whole game down. Below the target the leveler lifts the
/// signal by the shortfall, up to [`AutoLeveler::MAX_BOOST_DB`]. Above the
/// target it compresses at [`AutoLeveler::RATIO`]:1, so the loudest moments
/// still stand out. On near-silence it holds its last gain instead of winding
/// up to maximum boost and slamming the next sound.
pub struct AutoLeveler {
    env: f32,
    gain_db: f32,
    attack: f32,
    release: f32,
    window: f32,
    enabled: bool,
}

impl AutoLeveler {
    /// Where the average level should land, in decibels full scale.
    pub const TARGET_DB: f32 = -16.0;
    /// Output growth per unit of input growth above the target.
    pub const RATIO: f32 = 3.0;
    pub const ATTACK_MS: f32 = 50.0;
    pub const RELEASE_MS: f32 = 400.0;
    /// Never lift a quiet program more than this.
    pub const MAX_BOOST_DB: f32 = 12.0;
    /// Never cut a loud program more than this.
    pub const MAX_CUT_DB: f32 = 18.0;
    /// Below this the detector is treated as silence and the gain is held.
    pub const FLOOR_DB: f32 = -55.0;

    pub fn new(sample_rate: f32) -> Self {
        Self {
            env: 0.0,
            gain_db: 0.0,
            attack: smooth_coeff(Self::ATTACK_MS / 1_000.0, sample_rate),
            release: smooth_coeff(Self::RELEASE_MS / 1_000.0, sample_rate),
            window: smooth_coeff(0.050, sample_rate),
            enabled: false,
        }
    }

    /// Turning the leveler on or off starts from unity, so the channel does
    /// not jump by whatever gain the last program needed.
    pub fn set_enabled(&mut self, enabled: bool, sample_rate: f32) {
        if enabled != self.enabled {
            self.enabled = enabled;
            self.env = 0.0;
            self.gain_db = 0.0;
        }
        self.attack = smooth_coeff(Self::ATTACK_MS / 1_000.0, sample_rate);
        self.release = smooth_coeff(Self::RELEASE_MS / 1_000.0, sample_rate);
        // The RMS window is slower than one cycle and faster than a sentence.
        self.window = smooth_coeff(0.050, sample_rate);
    }

    /// Feed the level of one frame (the louder of the two sides) and get the
    /// linear gain for that frame.
    pub fn gain_for(&mut self, level: f32) -> f32 {
        if !self.enabled {
            return 1.0;
        }
        let power = level * level;
        self.env += (power - self.env) * self.window;
        let rms = self.env.sqrt();
        if !rms.is_finite() || rms < db_to_lin(Self::FLOOR_DB) {
            return db_to_lin(self.gain_db);
        }
        let over_db = lin_to_db(rms) - Self::TARGET_DB;
        let desired_db = if over_db > 0.0 {
            // Above the target, move by the compressor slope.
            -over_db * (1.0 - 1.0 / Self::RATIO)
        } else {
            // Below the target, lift the shortfall.
            -over_db
        }
        .clamp(-Self::MAX_CUT_DB, Self::MAX_BOOST_DB);
        let coeff = if desired_db < self.gain_db {
            self.attack
        } else {
            self.release
        };
        self.gain_db += (desired_db - self.gain_db) * coeff;
        db_to_lin(self.gain_db)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_near(actual: f32, expected: f32, tol: f32) {
        assert!(
            (actual - expected).abs() <= tol,
            "expected {expected} ± {tol}, got {actual}"
        );
    }

    #[test]
    fn gate_closes_on_silence_and_opens_on_a_loud_signal() {
        let mut gate = Gate::new(48_000.0);
        gate.set(
            &GateParams {
                enabled: true,
                threshold_db: -20.0,
                range_db: -40.0,
                attack_ms: 0.0,
                hold_ms: 0.0,
                release_ms: 0.0,
                hysteresis_db: 4.0,
            },
            48_000.0,
        );

        let mut quiet_gain = 1.0;
        for _ in 0..2_000 {
            quiet_gain = gate.gain_for(0.001);
        }
        let floor = db_to_lin(-40.0);
        assert!(
            (quiet_gain - floor).abs() < 0.02,
            "quiet gain was {quiet_gain}, floor {floor}"
        );

        let mut loud_gain = 0.0;
        for _ in 0..4_000 {
            loud_gain = gate.gain_for(0.5);
        }
        assert_near(loud_gain, 1.0, 0.02);
    }

    #[test]
    fn gate_holds_through_a_short_dip_and_does_not_mute() {
        let mut gate = Gate::new(48_000.0);
        gate.set(&GateParams::default().mild_with_model(), 48_000.0);
        // Default is off. Turn the gentle gate on.
        gate.set(
            &GateParams {
                enabled: true,
                ..GateParams::default()
            },
            48_000.0,
        );
        let voice = db_to_lin(-28.0);
        let mut gain = 0.0;
        for _ in 0..8_000 {
            gain = gate.gain_for(voice);
        }
        assert!(gain > 0.9, "voice was ducked to {gain}");
        // 100 ms of silence is inside the 150 ms hold, so the gain stays up.
        for _ in 0..(48_000 / 10) {
            gain = gate.gain_for(0.0);
        }
        assert!(gain > 0.5, "hold let the gate close early, gain {gain}");
    }

    #[test]
    fn disabled_gate_does_not_change_level() {
        let mut gate = Gate::new(48_000.0);
        gate.set(
            &GateParams {
                enabled: false,
                ..GateParams::default()
            },
            48_000.0,
        );
        assert_near(gate.gain_for(0.0001), 1.0, 1.0e-6);
    }

    #[test]
    fn compressor_matches_the_textbook_ratio() {
        // 0 dB in, threshold -20 dB, ratio 4:1, no makeup.
        // Output = -20 + (0 - -20) / 4 = -15 dB.
        let mut comp = Compressor::new(48_000.0);
        comp.set(
            &CompressorParams {
                enabled: true,
                threshold_db: -20.0,
                ratio: 4.0,
                attack_ms: 0.0,
                release_ms: 20.0,
                makeup_db: 0.0,
                knee_db: 0.0,
            },
            48_000.0,
        );
        let mut gain = 0.0;
        for _ in 0..8_000 {
            gain = comp.gain_for(1.0);
        }
        let got_db = lin_to_db(gain);
        assert_near(got_db, -15.0, 0.4);
    }

    #[test]
    fn compressor_leaves_a_quiet_signal_alone() {
        let mut comp = Compressor::new(48_000.0);
        comp.set(
            &CompressorParams {
                enabled: true,
                threshold_db: -12.0,
                ratio: 4.0,
                attack_ms: 0.0,
                release_ms: 10.0,
                makeup_db: 0.0,
                knee_db: 0.0,
            },
            48_000.0,
        );
        let mut gain = 0.0;
        let quiet = db_to_lin(-30.0);
        for _ in 0..4_000 {
            gain = comp.gain_for(quiet);
        }
        assert_near(gain, 1.0, 0.05);
    }

    #[test]
    fn auto_leveler_lifts_a_quiet_program_toward_the_target() {
        let mut leveler = AutoLeveler::new(48_000.0);
        leveler.set_enabled(true, 48_000.0);
        let quiet = db_to_lin(-26.0);
        let mut gain = 1.0;
        for _ in 0..(48_000 * 4) {
            gain = leveler.gain_for(quiet);
        }
        let out_db = lin_to_db(quiet * gain);
        assert_near(out_db, AutoLeveler::TARGET_DB, 1.0);
    }

    #[test]
    fn auto_leveler_compresses_a_hot_program_at_the_ratio() {
        let mut leveler = AutoLeveler::new(48_000.0);
        leveler.set_enabled(true, 48_000.0);
        let hot = 0.5;
        let mut gain = 1.0;
        for _ in 0..(48_000 * 4) {
            gain = leveler.gain_for(hot);
        }
        let over = lin_to_db(hot) - AutoLeveler::TARGET_DB;
        let expected = -over * (1.0 - 1.0 / AutoLeveler::RATIO);
        assert_near(lin_to_db(gain), expected, 1.0);
    }

    #[test]
    fn auto_leveler_holds_on_silence_and_off_is_unity() {
        let mut leveler = AutoLeveler::new(48_000.0);
        leveler.set_enabled(true, 48_000.0);
        for _ in 0..(48_000 * 4) {
            leveler.gain_for(0.1);
        }
        // Let the RMS window fall to the floor first; the gain may still be
        // gliding while there is signal in the window.
        for _ in 0..(48_000 * 4) {
            leveler.gain_for(0.0);
        }
        let held = leveler.gain_for(0.0);
        for _ in 0..(48_000 * 4) {
            leveler.gain_for(0.0);
        }
        assert_near(leveler.gain_for(0.0), held, 1.0e-4);

        let mut off = AutoLeveler::new(48_000.0);
        off.set_enabled(false, 48_000.0);
        assert_near(off.gain_for(0.001), 1.0, 1.0e-6);
    }
}
