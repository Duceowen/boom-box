// Copyright (C) 2026 Boom-Box contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Low-cost acoustic echo cancellation for headset sidetone.
//!
//! The reference is the audio being played into the headphones. A normalized
//! least-mean-squares filter learns how much of that signal leaked into the
//! microphone and subtracts it. Only the residual is sent to sidetone.

/// NLMS echo canceller. One instance handles one mono channel.
pub struct AcousticEchoCanceller {
    weights: Vec<f32>,
    history: Vec<f32>,
    position: usize,
    step: f32,
    leak: f32,
}

impl AcousticEchoCanceller {
    /// `taps` sets how many samples of echo tail can be cancelled. 1024 taps is
    /// about 21 ms at 48 kHz; 2048 is about 43 ms.
    pub fn new(taps: usize) -> Self {
        let taps = taps.max(8);
        Self {
            weights: vec![0.0; taps],
            history: vec![0.0; taps],
            position: 0,
            step: 0.12,
            leak: 0.99999,
        }
    }

    pub fn reset(&mut self) {
        self.weights.fill(0.0);
        self.history.fill(0.0);
        self.position = 0;
    }

    /// Cancel the headphone echo in `mic`. `reference` is the headphone signal.
    /// Returns the residual that should be used for sidetone.
    pub fn process(&mut self, mic: f32, reference: f32) -> f32 {
        if !mic.is_finite() || !reference.is_finite() {
            return 0.0;
        }
        self.history[self.position] = reference;
        let taps = self.weights.len();
        let mut estimate = 0.0f32;
        let mut energy = 0.0f32;
        for i in 0..taps {
            let idx = (self.position + taps - i) % taps;
            let x = self.history[idx];
            estimate += self.weights[i] * x;
            energy += x * x;
        }
        let residual = mic - estimate;
        let norm = energy + 1.0e-6;
        let update = self.step * residual / norm;
        for i in 0..taps {
            let idx = (self.position + taps - i) % taps;
            let x = self.history[idx];
            self.weights[i] = self.weights[i] * self.leak + update * x;
        }
        self.position = (self.position + 1) % taps;
        residual.clamp(-4.0, 4.0)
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
        for n in 0..4000 {
            let t = n as f32 / 48_000.0;
            let reference = 0.3 * (2.0 * std::f32::consts::PI * 440.0 * t).sin()
                + 0.1 * (2.0 * std::f32::consts::PI * 130.0 * t).sin();
            history[n % history_len] = reference;
            let delayed = history[(n + 1) % history_len];
            let mic = delayed + 0.001;
            let residual = aec.process(mic, reference);
            if n > 3000 {
                before += mic.abs();
                after += residual.abs();
            }
        }
        assert!(after < before * 0.25, "echo not cancelled: {after} vs {before}");
    }

    #[test]
    fn passes_a_voice_not_present_in_the_reference() {
        let mut aec = AcousticEchoCanceller::new(256);
        let mut total = 0.0f32;
        for n in 0..2000 {
            let t = n as f32 / 48_000.0;
            let reference = 0.2 * (2.0 * std::f32::consts::PI * 100.0 * t).sin();
            let voice = 0.1 * (2.0 * std::f32::consts::PI * 1_000.0 * t).sin();
            let residual = aec.process(reference + voice, reference);
            if n > 1000 {
                total += residual.abs();
            }
        }
        assert!(total > 5.0, "voice was cancelled: {total}");
    }
}
