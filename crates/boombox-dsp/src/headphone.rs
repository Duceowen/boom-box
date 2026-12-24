// Copyright (C) 2026 BoomBox contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! What you hear in the headphones, after the channels are mixed.
//!
//! headset correction -> fuller bass at low volume -> bass control
//! -> crossfeed -> (makeup, set by the mixer) -> look-ahead limiter
//!
//! Nothing here adds reverb or echo. Every stage except the limiter is a
//! handful of small filters, and the limiter looks 1.5 ms ahead so it can turn
//! a peak down before it arrives instead of bending the waveform.

use serde::{Deserialize, Serialize};

use crate::{db_to_lin, lin_to_db, smooth_coeff, Biquad, FilterKind};

/// A headset whose own peaks and dips we correct toward a neutral curve.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HeadsetProfile {
    #[default]
    Off,
    #[serde(rename = "astro_a50x", alias = "astro_a50_x")]
    AstroA50X,
}

impl HeadsetProfile {
    pub fn all() -> [HeadsetProfile; 2] {
        [HeadsetProfile::Off, HeadsetProfile::AstroA50X]
    }

    pub fn label_key(self) -> &'static str {
        match self {
            HeadsetProfile::Off => "hp.profile.off",
            HeadsetProfile::AstroA50X => "hp.profile.astro_a50x",
        }
    }

    /// Preamp in dB and the filters, as published.
    fn correction(self) -> (f32, &'static [(FilterKind, f32, f32, f32)]) {
        match self {
            HeadsetProfile::Off => (0.0, &[]),
            // AutoEq (MIT), "ASTRO Gaming A50 X" measured by Filk, parametric
            // EQ toward the AutoEq default target. Kind, Hz, dB, Q.
            HeadsetProfile::AstroA50X => (
                -4.5,
                &[
                    (FilterKind::LowShelf, 105.0, 4.5, 0.70),
                    (FilterKind::Peak, 3850.0, 4.9, 2.25),
                    (FilterKind::Peak, 1102.0, -2.8, 2.41),
                    (FilterKind::Peak, 51.0, -5.4, 0.65),
                    (FilterKind::Peak, 2598.0, -1.4, 2.23),
                    (FilterKind::Peak, 6426.0, -1.1, 5.23),
                    (FilterKind::Peak, 175.0, 0.5, 2.74),
                    (FilterKind::Peak, 279.0, -0.3, 2.00),
                    (FilterKind::Peak, 697.0, -0.6, 4.45),
                ],
            ),
        }
    }
}

/// How hard big low-frequency hits are held back.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BassMode {
    /// Bass passes as it is.
    Natural,
    /// Normal bass is untouched; only the biggest hits are turned down.
    #[default]
    Controlled,
    /// Holds the bass back earlier, for loud games or sensitive ears.
    Tight,
}

impl BassMode {
    pub fn all() -> [BassMode; 3] {
        [BassMode::Natural, BassMode::Controlled, BassMode::Tight]
    }

    pub fn label_key(self) -> &'static str {
        match self {
            BassMode::Natural => "hp.bass.natural",
            BassMode::Controlled => "hp.bass.controlled",
            BassMode::Tight => "hp.bass.tight",
        }
    }

    /// Threshold (dBFS of the bass band), ratio, deepest cut in dB.
    fn settings(self) -> Option<(f32, f32, f32)> {
        match self {
            BassMode::Natural => None,
            BassMode::Controlled => Some((-14.0, 3.0, 8.0)),
            BassMode::Tight => Some((-20.0, 4.0, 12.0)),
        }
    }
}

/// How much of each side is blended into the other.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Crossfeed {
    Off,
    #[default]
    Light,
    Medium,
    Strong,
}

impl Crossfeed {
    pub fn all() -> [Crossfeed; 4] {
        [Crossfeed::Off, Crossfeed::Light, Crossfeed::Medium, Crossfeed::Strong]
    }

    pub fn label_key(self) -> &'static str {
        match self {
            Crossfeed::Off => "hp.crossfeed.off",
            Crossfeed::Light => "hp.crossfeed.light",
            Crossfeed::Medium => "hp.crossfeed.medium",
            Crossfeed::Strong => "hp.crossfeed.strong",
        }
    }

    /// Cut-off in Hz, and how far below the direct sound the far ear hears a
    /// hard-panned low note, in dB. 700 Hz follows Bauer's crossfeed.
    fn settings(self) -> Option<(f32, f32)> {
        match self {
            Crossfeed::Off => None,
            Crossfeed::Light => Some((700.0, -9.0)),
            Crossfeed::Medium => Some((700.0, -6.0)),
            Crossfeed::Strong => Some((700.0, -4.0)),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HeadphoneParams {
    pub profile: HeadsetProfile,
    pub bass: BassMode,
    /// More bass when the master fader is low, where ears hear less of it.
    pub loudness: bool,
    pub crossfeed: Crossfeed,
}

impl Default for HeadphoneParams {
    fn default() -> Self {
        Self {
            profile: HeadsetProfile::Off,
            bass: BassMode::Controlled,
            loudness: true,
            crossfeed: Crossfeed::Light,
        }
    }
}

/// Bass band split for the bass control (Hz).
const BASS_SPLIT_HZ: f32 = 120.0;
/// Loudness shelf corner (Hz) and its most boost (dB).
const LOUDNESS_HZ: f32 = 100.0;
const LOUDNESS_MAX_DB: f32 = 4.0;
/// Look-ahead for the limiter: 72 samples, 1.5 ms at 48 kHz.
pub const LIMITER_LOOKAHEAD: usize = 72;

pub struct HeadphoneChain {
    sample_rate: f32,
    params: Option<HeadphoneParams>,
    // Correction.
    preamp: f32,
    filters: [[Biquad; 10]; 2],
    filter_count: usize,
    // Loudness.
    loudness_db: f32,
    loudness: [Biquad; 2],
    // Bass control.
    bass_split: [[Biquad; 2]; 2],
    bass_high: [[Biquad; 2]; 2],
    bass: Option<(f32, f32, f32)>,
    bass_env: f32,
    bass_gain: f32,
    bass_attack: f32,
    bass_release: f32,
    // Crossfeed.
    crossfeed: Option<CrossfeedState>,
    // Limiter.
    limiter: Limiter,
}

impl HeadphoneChain {
    pub fn new(sample_rate: f32) -> Self {
        let lp = Biquad::design(FilterKind::LowPass, BASS_SPLIT_HZ, 0.0, std::f32::consts::FRAC_1_SQRT_2, sample_rate);
        let hp = Biquad::design(FilterKind::HighPass, BASS_SPLIT_HZ, 0.0, std::f32::consts::FRAC_1_SQRT_2, sample_rate);
        Self {
            sample_rate,
            params: None,
            preamp: 1.0,
            filters: [[Biquad::identity(); 10]; 2],
            filter_count: 0,
            loudness_db: 0.0,
            loudness: [Biquad::identity(); 2],
            // Two Butterworth stages make a Linkwitz-Riley low-pass.
            bass_split: [[lp; 2]; 2],
            bass_high: [[hp; 2]; 2],
            bass: None,
            bass_env: 0.0,
            bass_gain: 1.0,
            bass_attack: smooth_coeff(0.010, sample_rate),
            bass_release: smooth_coeff(0.150, sample_rate),
            crossfeed: None,
            limiter: Limiter::new(sample_rate),
        }
    }

    /// Cheap to call every block: filters are only redesigned on a change.
    /// `master` is the master fader (0..1.5), used by the loudness shelf.
    pub fn set(&mut self, params: &HeadphoneParams, master: f32) {
        if self.params.as_ref() != Some(params) {
            let old = self.params.replace(*params);
            if old.map(|p| p.profile) != Some(params.profile) {
                let (preamp, list) = params.profile.correction();
                self.preamp = db_to_lin(preamp);
                self.filter_count = list.len().min(10);
                for side in &mut self.filters {
                    for (slot, &(kind, hz, db, q)) in side.iter_mut().zip(list) {
                        *slot = Biquad::design(kind, hz, db, q, self.sample_rate);
                    }
                }
            }
            self.bass = params.bass.settings();
            if old.map(|p| p.crossfeed) != Some(params.crossfeed) {
                self.crossfeed = params
                    .crossfeed
                    .settings()
                    .map(|(hz, db)| CrossfeedState::new(hz, db, self.sample_rate));
            }
        }
        // Fuller bass as the fader comes down: a quarter of the cut, in dB,
        // comes back as bass, up to LOUDNESS_MAX_DB. Nothing at full volume.
        let wanted = if params.loudness && master > 0.0 {
            (-lin_to_db(master.min(1.0)) * 0.25).clamp(0.0, LOUDNESS_MAX_DB)
        } else {
            0.0
        };
        if (wanted - self.loudness_db).abs() > 0.1 {
            self.loudness_db = wanted;
            let shelf = Biquad::design(FilterKind::LowShelf, LOUDNESS_HZ, wanted, 0.7, self.sample_rate);
            for side in &mut self.loudness {
                side.copy_coeffs_from(&shelf);
            }
        }
    }

    /// Everything before the makeup gain, in place on interleaved stereo.
    pub fn shape(&mut self, buffer: &mut [f32]) {
        for frame in buffer.chunks_exact_mut(2) {
            let mut l = frame[0] * self.preamp;
            let mut r = frame[1] * self.preamp;
            for i in 0..self.filter_count {
                l = self.filters[0][i].process(l);
                r = self.filters[1][i].process(r);
            }
            if self.loudness_db > 0.0 {
                l = self.loudness[0].process(l);
                r = self.loudness[1].process(r);
            }
            // Split at 120 Hz with matched Linkwitz-Riley filters, whose two
            // halves add back to the full signal. The low half is turned down
            // when it gets too big, then the two are added back together.
            if let Some((threshold, ratio, max_cut)) = self.bass {
                let mut low = [l, r];
                let mut high = [l, r];
                for side in 0..2 {
                    for stage in 0..2 {
                        low[side] = self.bass_split[side][stage].process(low[side]);
                        high[side] = self.bass_high[side][stage].process(high[side]);
                    }
                }
                let level = low[0].abs().max(low[1].abs());
                let coeff = if level > self.bass_env { self.bass_attack } else { self.bass_release };
                self.bass_env += (level - self.bass_env) * coeff;
                let over = lin_to_db(self.bass_env) - threshold;
                let cut = if over > 0.0 { (over * (1.0 - 1.0 / ratio)).min(max_cut) } else { 0.0 };
                self.bass_gain = db_to_lin(-cut);
                l = high[0] + self.bass_gain * low[0];
                r = high[1] + self.bass_gain * low[1];
            } else {
                self.bass_gain = 1.0;
            }
            if let Some(cross) = &mut self.crossfeed {
                (l, r) = cross.process(l, r);
            }
            frame[0] = if l.is_finite() { l } else { 0.0 };
            frame[1] = if r.is_finite() { r } else { 0.0 };
        }
    }

    /// The look-ahead limiter, in place. Delays the audio by LIMITER_LOOKAHEAD.
    pub fn limit(&mut self, buffer: &mut [f32], ceiling: f32) {
        self.limiter.process(buffer, ceiling);
    }

    /// How far the bass is being held back right now, in dB (0 or less).
    pub fn bass_reduction_db(&self) -> f32 {
        lin_to_db(self.bass_gain)
    }
}

/// Crossfeed: below the cut-off, part of each side is moved across to the
/// other ear, the way a speaker on one side still reaches the far ear with
/// its lower notes. Each ear gets `k` times the low-passed difference of the
/// two sides, so anything in the center (voices, a lead instrument) passes
/// exactly unchanged, and the treble keeps its full separation and detail.
struct CrossfeedState {
    coeff: f32,
    k: f32,
    lo: [f32; 2],
}

impl CrossfeedState {
    /// `cross_db`: how far below the direct sound the far ear hears a hard-
    /// panned low note.
    fn new(cut_hz: f32, cross_db: f32, sample_rate: f32) -> Self {
        let ratio = db_to_lin(cross_db);
        Self {
            coeff: 1.0 - (-std::f32::consts::TAU * cut_hz / sample_rate).exp(),
            k: ratio / (1.0 + ratio),
            lo: [0.0; 2],
        }
    }

    fn process(&mut self, l: f32, r: f32) -> (f32, f32) {
        self.lo[0] += (l - self.lo[0]) * self.coeff;
        self.lo[1] += (r - self.lo[1]) * self.coeff;
        let moved = self.k * (self.lo[1] - self.lo[0]);
        (l + moved, r - moved)
    }
}

/// Peak limiter that never lets a sample past the ceiling and never bends the
/// waveform. Each sample's needed gain is held for the look-ahead time, eased
/// back up slowly, and averaged over the look-ahead, so the gain has fully
/// arrived by the time the loud sample comes out of the delay.
pub struct Limiter {
    delay: Vec<[f32; 2]>,
    /// Needed gains over the last look-ahead, for the running minimum.
    needed: Vec<f32>,
    /// Gains feeding the moving average.
    average: Vec<f32>,
    sum: f64,
    pos: usize,
    held: f32,
    release: f32,
}

impl Limiter {
    pub fn new(sample_rate: f32) -> Self {
        Self {
            delay: vec![[0.0; 2]; LIMITER_LOOKAHEAD],
            needed: vec![1.0; LIMITER_LOOKAHEAD],
            average: vec![1.0; LIMITER_LOOKAHEAD],
            sum: LIMITER_LOOKAHEAD as f64,
            pos: 0,
            held: 1.0,
            release: smooth_coeff(0.080, sample_rate),
        }
    }

    /// In place, stereo pairs. Delays the audio by LIMITER_LOOKAHEAD.
    pub fn process(&mut self, buffer: &mut [f32], ceiling: f32) {
        let n = LIMITER_LOOKAHEAD;
        for frame in buffer.chunks_exact_mut(2) {
            let peak = frame[0].abs().max(frame[1].abs());
            let need = if peak > ceiling { ceiling / peak } else { 1.0 };
            self.needed[self.pos] = need;
            // 72 values: a plain scan is cheaper than bookkeeping at this size.
            let lowest = self.needed.iter().copied().fold(1.0f32, f32::min);
            self.held = if lowest < self.held { lowest } else { self.held + (lowest - self.held) * self.release };
            self.sum += self.held as f64 - self.average[self.pos] as f64;
            self.average[self.pos] = self.held;
            let gain = ((self.sum / n as f64) as f32).min(1.0);
            let out = self.delay[self.pos];
            self.delay[self.pos] = [frame[0], frame[1]];
            self.pos = (self.pos + 1) % n;
            frame[0] = out[0] * gain;
            frame[1] = out[1] * gain;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SR: f32 = 48_000.0;

    fn tone(freq: f32, amp: f32, frames: usize, right: f32) -> Vec<f32> {
        let mut out = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let s = amp * (std::f32::consts::TAU * freq * i as f32 / SR).sin();
            out.push(s);
            out.push(s * right);
        }
        out
    }

    fn rms(buffer: &[f32], side: usize) -> f32 {
        let tail = &buffer[buffer.len() / 2..];
        let samples: Vec<f32> = tail.iter().skip(side).step_by(2).copied().collect();
        (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt()
    }

    fn params(profile: HeadsetProfile, bass: BassMode, crossfeed: Crossfeed) -> HeadphoneParams {
        HeadphoneParams { profile, bass, loudness: false, crossfeed }
    }

    #[test]
    fn everything_off_is_a_copy() {
        let mut chain = HeadphoneChain::new(SR);
        chain.set(&params(HeadsetProfile::Off, BassMode::Natural, Crossfeed::Off), 1.0);
        let input = tone(60.0, 0.5, 4_800, 0.3);
        let mut out = input.clone();
        chain.shape(&mut out);
        for (a, b) in input.iter().zip(&out) {
            assert!((a - b).abs() < 1.0e-6);
        }
    }

    #[test]
    fn quiet_bass_is_not_touched_by_bass_control() {
        let mut chain = HeadphoneChain::new(SR);
        chain.set(&params(HeadsetProfile::Off, BassMode::Controlled, Crossfeed::Off), 1.0);
        let input = tone(60.0, 0.05, 24_000, 1.0);
        let mut out = input.clone();
        chain.shape(&mut out);
        let change = lin_to_db(rms(&out, 0) / rms(&input, 0));
        assert!(change.abs() < 0.1, "quiet bass changed by {change} dB");
    }

    #[test]
    fn a_huge_bass_hit_is_held_back_but_not_removed() {
        let mut chain = HeadphoneChain::new(SR);
        chain.set(&params(HeadsetProfile::Off, BassMode::Controlled, Crossfeed::Off), 1.0);
        let input = tone(50.0, 0.9, 24_000, 1.0);
        let mut out = input.clone();
        chain.shape(&mut out);
        let change = lin_to_db(rms(&out, 0) / rms(&input, 0));
        assert!(change < -3.0, "big bass only changed {change} dB");
        assert!(change > -9.0, "big bass was cut too far: {change} dB");
    }

    #[test]
    fn bass_control_leaves_the_treble_alone() {
        let mut chain = HeadphoneChain::new(SR);
        chain.set(&params(HeadsetProfile::Off, BassMode::Tight, Crossfeed::Off), 1.0);
        let input = tone(3_000.0, 0.9, 24_000, 1.0);
        let mut out = input.clone();
        chain.shape(&mut out);
        let change = lin_to_db(rms(&out, 0) / rms(&input, 0));
        assert!(change.abs() < 0.2, "treble changed by {change} dB");
    }

    #[test]
    fn crossfeed_keeps_mono_level_and_feeds_a_hard_panned_sound_across() {
        for setting in [Crossfeed::Light, Crossfeed::Medium, Crossfeed::Strong] {
            for freq in [50.0, 300.0, 1_000.0, 4_000.0, 12_000.0] {
                let mut chain = HeadphoneChain::new(SR);
                chain.set(&params(HeadsetProfile::Off, BassMode::Natural, setting), 1.0);
                let input = tone(freq, 0.3, 24_000, 1.0);
                let mut out = input.clone();
                chain.shape(&mut out);
                let change = lin_to_db(rms(&out, 0) / rms(&input, 0));
                assert!(change.abs() < 1.5, "{setting:?} changed mono {freq} Hz by {change} dB");
            }
            let mut chain = HeadphoneChain::new(SR);
            chain.set(&params(HeadsetProfile::Off, BassMode::Natural, setting), 1.0);
            let mut out = tone(300.0, 0.3, 24_000, 0.0);
            chain.shape(&mut out);
            let bleed = lin_to_db(rms(&out, 1) / rms(&out, 0));
            assert!(bleed > -20.0 && bleed < -2.0, "{setting:?} fed {bleed} dB across");
        }
    }

    #[test]
    fn a50x_correction_follows_the_published_curve() {
        let mut chain = HeadphoneChain::new(SR);
        chain.set(&params(HeadsetProfile::AstroA50X, BassMode::Natural, Crossfeed::Off), 1.0);
        let mut reference = Vec::new();
        for (freq, _) in [(1_000.0, 0), (3_850.0, 0)] {
            let input = tone(freq, 0.1, 24_000, 1.0);
            let mut out = input.clone();
            chain.shape(&mut out);
            reference.push(lin_to_db(rms(&out, 0) / rms(&input, 0)));
        }
        // The presence lift around 3.85 kHz sits well above 1 kHz.
        assert!(reference[1] - reference[0] > 5.0, "{reference:?}");
    }

    #[test]
    fn loudness_adds_bass_only_when_the_fader_is_down() {
        let mut chain = HeadphoneChain::new(SR);
        let p = HeadphoneParams { loudness: true, ..params(HeadsetProfile::Off, BassMode::Natural, Crossfeed::Off) };
        chain.set(&p, 1.0);
        assert_eq!(chain.loudness_db, 0.0);
        chain.set(&p, 0.25);
        assert!((chain.loudness_db - 3.0).abs() < 0.2, "{}", chain.loudness_db);
    }

    #[test]
    fn limiter_holds_the_ceiling_without_bending_quiet_audio() {
        let mut chain = HeadphoneChain::new(SR);
        let mut loud = tone(100.0, 1.6, 9_600, 1.0);
        chain.limit(&mut loud, 0.99);
        let peak = loud.iter().fold(0.0f32, |m, s| m.max(s.abs()));
        assert!(peak <= 0.99 + 1.0e-4, "limiter let {peak} through");

        let mut chain = HeadphoneChain::new(SR);
        let input = tone(1_000.0, 0.5, 4_800, 1.0);
        let mut quiet = input.clone();
        chain.limit(&mut quiet, 0.99);
        let shift = LIMITER_LOOKAHEAD * 2;
        for (a, b) in input.iter().zip(&quiet[shift..]) {
            assert!((a - b).abs() < 1.0e-6, "quiet audio was changed");
        }
    }

    #[test]
    fn a_sudden_peak_is_caught_before_it_arrives() {
        let mut chain = HeadphoneChain::new(SR);
        let mut buffer = vec![0.1f32; 2_000];
        buffer[1_000] = 1.8;
        buffer[1_001] = -1.8;
        chain.limit(&mut buffer, 0.99);
        let peak = buffer.iter().fold(0.0f32, |m, s| m.max(s.abs()));
        assert!(peak <= 0.99 + 1.0e-4, "spike reached {peak}");
    }
}
