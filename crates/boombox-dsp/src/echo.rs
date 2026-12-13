// Copyright (C) 2026 BoomBox contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Acoustic echo cancellation for ambient sidetone.
//!
//! The reference is the audio being played into the headphones. The canceller
//! first aligns the reference to the microphone by cross-correlation, then uses
//! a conservative NLMS filter with double-talk protection. Freezing adaptation
//! while the user speaks is what prevents the metallic "monster" artifacts of
//! an unconstrained adaptive filter.

// The reference is Boom-Box's mix before Windows' playback buffer and the
// headset's wireless link, so the echo can arrive up to ~85 ms later.
const REFERENCE_LEN: usize = 8192;
const MIC_LEN: usize = 2048;
const MAX_LAG: usize = 4096;
const ALIGN_WINDOW: usize = 1024;
const ALIGN_PERIOD: usize = 4096;
const ALIGN_STEP: usize = 4;

/// Conservative NLMS echo canceller with delay alignment and double-talk
/// protection. One instance handles one mono signal.
pub struct AcousticEchoCanceller {
    weights: Vec<f32>,
    reference: Vec<f32>,
    mic_history: Vec<f32>,
    ref_pos: usize,
    mic_pos: usize,
    sample_count: usize,
    lag: usize,
    candidate_lag: usize,
    candidate_hits: u8,
    step: f32,
    leak: f32,
    mic_energy: f32,
    ref_energy: f32,
    frozen: bool,
}

impl AcousticEchoCanceller {
    /// `taps` is the tail length after delay alignment. 512 is about 10.7 ms.
    pub fn new(taps: usize) -> Self {
        let taps = taps.max(32);
        Self {
            weights: vec![0.0; taps],
            reference: vec![0.0; REFERENCE_LEN],
            mic_history: vec![0.0; MIC_LEN],
            ref_pos: 0,
            mic_pos: 0,
            sample_count: 0,
            lag: 0,
            candidate_lag: 0,
            candidate_hits: 0,
            step: 0.02,
            leak: 0.999995,
            mic_energy: 0.0,
            ref_energy: 0.0,
            frozen: false,
        }
    }

    pub fn reset(&mut self) {
        self.weights.fill(0.0);
        self.reference.fill(0.0);
        self.mic_history.fill(0.0);
        self.ref_pos = 0;
        self.mic_pos = 0;
        self.sample_count = 0;
        self.lag = 0;
        self.candidate_lag = 0;
        self.candidate_hits = 0;
        self.mic_energy = 0.0;
        self.ref_energy = 0.0;
        self.frozen = false;
    }

    /// Detected delay between headset output and the echo in the microphone.
    pub fn lag(&self) -> usize {
        self.lag
    }

    /// True when adaptation is currently frozen because of double talk.
    pub fn is_frozen(&self) -> bool {
        self.frozen
    }

    /// Cancel headset echo in `mic`. `reference` is the headset signal.
    /// Returns the residual intended for sidetone.
    pub fn process(&mut self, mic: f32, reference: f32) -> f32 {
        if !mic.is_finite() || !reference.is_finite() {
            return 0.0;
        }

        self.reference[self.ref_pos] = reference;
        self.mic_history[self.mic_pos] = mic;

        if self.sample_count % ALIGN_PERIOD == 0 && self.sample_count > ALIGN_WINDOW {
            self.align();
        }

        // Energy envelopes drive double-talk protection.
        self.mic_energy = 0.997 * self.mic_energy + 0.003 * mic * mic;
        let aligned = self.reference_at(self.lag);
        self.ref_energy = 0.997 * self.ref_energy + 0.003 * aligned * aligned;

        let no_reference = self.ref_energy < 1.0e-7;
        // Near-end speech, typing, or room noise: freeze the filter so it does
        // not try to model us as if we were echo.
        let near_end = self.mic_energy > self.ref_energy * 25.0 && self.mic_energy > 1.0e-5;
        self.frozen = no_reference || near_end;

        let taps = self.weights.len();
        let mut estimate = 0.0f32;
        let mut energy = 0.0f32;
        for i in 0..taps {
            let x = self.reference_at(self.lag + i);
            estimate += self.weights[i] * x;
            energy += x * x;
        }

        // Never subtract more than the microphone signal itself. This is the
        // single biggest guard against metallic artifacts.
        let ceiling = mic.abs() + 1.0e-6;
        estimate = estimate.clamp(-ceiling, ceiling);
        let residual = mic - estimate;

        if !self.frozen {
            let norm = energy + 1.0e-5;
            let update = self.step * residual / norm;
            for i in 0..taps {
                let x = self.reference_at(self.lag + i);
                self.weights[i] = self.weights[i] * self.leak + update * x;
            }
        }

        self.ref_pos = (self.ref_pos + 1) % REFERENCE_LEN;
        self.mic_pos = (self.mic_pos + 1) % MIC_LEN;
        self.sample_count = self.sample_count.wrapping_add(1);
        residual.clamp(-4.0, 4.0)
    }

    fn reference_at(&self, delay: usize) -> f32 {
        let delay = delay.min(REFERENCE_LEN - 1);
        self.reference[(self.ref_pos + REFERENCE_LEN - delay) % REFERENCE_LEN]
    }

    fn align(&mut self) {
        let mut best_lag = self.lag;
        let mut best_score = -1.0f32;
        for lag in (0..=MAX_LAG).step_by(ALIGN_STEP) {
            let mut dot = 0.0f32;
            let mut mic_e = 0.0f32;
            let mut ref_e = 0.0f32;
            for n in (0..ALIGN_WINDOW).step_by(ALIGN_STEP) {
                let m = self.mic_history[(self.mic_pos + MIC_LEN - n) % MIC_LEN];
                let r = self.reference[(self.ref_pos + REFERENCE_LEN - (lag + n)) % REFERENCE_LEN];
                dot += m * r;
                mic_e += m * m;
                ref_e += r * r;
            }
            let score = dot * dot / (mic_e * ref_e + 1.0e-9);
            if score > best_score {
                best_score = score;
                best_lag = lag;
            }
        }
        // Only trust a clear correlation. Otherwise keep the previous delay.
        // Resetting the filter on every small wobble of the estimate is what
        // made ambient sidetone warble, so a new delay must be far from the
        // current one and win several checks in a row before it is used.
        if best_score <= 0.12 || best_lag.abs_diff(self.lag) <= ALIGN_STEP * 4 {
            self.candidate_hits = 0;
            return;
        }
        if best_lag.abs_diff(self.candidate_lag) <= ALIGN_STEP * 2 {
            self.candidate_hits = self.candidate_hits.saturating_add(1);
        } else {
            self.candidate_lag = best_lag;
            self.candidate_hits = 1;
        }
        if self.candidate_hits >= 3 || self.sample_count < ALIGN_PERIOD * 3 {
            self.weights.fill(0.0);
            self.lag = self.candidate_lag;
            self.candidate_hits = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancels_a_delayed_headphone_signal() {
        let mut aec = AcousticEchoCanceller::new(512);
        let delay = 80usize;
        let history_len = delay + 1;
        let mut history = vec![0.0f32; history_len];
        let mut before = 0.0f32;
        let mut after = 0.0f32;
        for n in 0..9000 {
            let t = n as f32 / 48_000.0;
            let reference = 0.3 * (2.0 * std::f32::consts::PI * 440.0 * t).sin()
                + 0.1 * (2.0 * std::f32::consts::PI * 130.0 * t).sin();
            history[n % history_len] = reference;
            let delayed = history[(n + 1) % history_len];
            let mic = delayed + 0.001;
            let residual = aec.process(mic, reference);
            if n > 7000 {
                before += mic.abs();
                after += residual.abs();
            }
        }
        assert!(after < before * 0.5, "echo not cancelled: {after} vs {before}");
    }

    #[test]
    fn passes_a_voice_not_present_in_the_reference() {
        let mut aec = AcousticEchoCanceller::new(256);
        let mut total = 0.0f32;
        for n in 0..4000 {
            let t = n as f32 / 48_000.0;
            let reference = 0.2 * (2.0 * std::f32::consts::PI * 100.0 * t).sin();
            let voice = 0.1 * (2.0 * std::f32::consts::PI * 1_000.0 * t).sin();
            let residual = aec.process(reference + voice, reference);
            if n > 2000 {
                total += residual.abs();
            }
        }
        assert!(total > 8.0, "voice was cancelled: {total}");
    }

    #[test]
    fn detects_reference_delay() {
        let mut aec = AcousticEchoCanceller::new(256);
        let delay = 300usize;
        let history_len = delay + 1;
        let mut history = vec![0.0f32; history_len];
        for n in 0..9000 {
            let t = n as f32 / 48_000.0;
            let reference = 0.12 * (2.0 * std::f32::consts::PI * 220.0 * t).sin()
                + 0.08 * (2.0 * std::f32::consts::PI * 331.0 * t).sin()
                + 0.06 * (2.0 * std::f32::consts::PI * 517.0 * t).sin()
                + 0.04 * (2.0 * std::f32::consts::PI * 733.0 * t).sin();
            history[n % history_len] = reference;
            let delayed = history[(n + 1) % history_len];
            let _ = aec.process(delayed, reference);
        }
        assert!(
            aec.lag().abs_diff(delay) <= 8,
            "wrong alignment: {} instead of {}",
            aec.lag(),
            delay
        );
    }
}
