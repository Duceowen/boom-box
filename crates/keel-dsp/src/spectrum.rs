// Copyright (C) 2026 Boom-Box contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Cheap real-time band-energy meter.
//!
//! This is not a laboratory spectrum analyzer. It is a cascade of one-pole
//! low-pass filters; subtracting adjacent outputs gives a useful "where is the
//! energy" view for diagnosing hiss, rumble, and sidetone feedback.

const CUTOFFS: [f32; 10] = [
    80.0, 160.0, 320.0, 640.0, 1_250.0, 2_500.0, 5_000.0, 8_000.0, 12_000.0, 18_000.0,
];

pub const SPECTRUM_BANDS: usize = CUTOFFS.len();

pub const SPECTRUM_LABELS: [&str; SPECTRUM_BANDS] = [
    "80", "160", "320", "640", "1.2k", "2.5k", "5k", "8k", "12k", "18k",
];

pub struct Spectrum {
    low: [f32; SPECTRUM_BANDS],
    coeff: [f32; SPECTRUM_BANDS],
    energy: [f32; SPECTRUM_BANDS],
}

impl Spectrum {
    pub fn new(sample_rate: f32) -> Self {
        let mut coeff = [0.0f32; SPECTRUM_BANDS];
        for (slot, cutoff) in coeff.iter_mut().zip(CUTOFFS) {
            *slot = 1.0 - (-2.0 * std::f32::consts::PI * cutoff / sample_rate).exp();
        }
        Self {
            low: [0.0; SPECTRUM_BANDS],
            coeff,
            energy: [0.0; SPECTRUM_BANDS],
        }
    }

    pub fn reset(&mut self) {
        self.low.fill(0.0);
        self.energy.fill(0.0);
    }

    pub fn process(&mut self, sample: f32) {
        let mut previous = 0.0f32;
        for i in 0..SPECTRUM_BANDS {
            let x = sample;
            self.low[i] += self.coeff[i] * (x - self.low[i]);
            let band = self.low[i] - previous;
            previous = self.low[i];
            self.energy[i] = 0.999 * self.energy[i] + 0.001 * band * band;
        }
        let top = self.low[SPECTRUM_BANDS - 1];
        let highest = sample - top;
        let last = &mut self.energy[SPECTRUM_BANDS - 1];
        *last = 0.999 * *last + 0.001 * highest * highest;
    }

    pub fn levels(&self) -> [f32; SPECTRUM_BANDS] {
        let mut out = [0.0f32; SPECTRUM_BANDS];
        for (slot, energy) in out.iter_mut().zip(self.energy) {
            *slot = energy.sqrt();
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn separates_low_and_high_energy() {
        let mut low = Spectrum::new(48_000.0);
        let mut high = Spectrum::new(48_000.0);
        for n in 0..4800 {
            let t = n as f32 / 48_000.0;
            low.process(0.5 * (2.0 * std::f32::consts::PI * 100.0 * t).sin());
            high.process(0.5 * (2.0 * std::f32::consts::PI * 6_000.0 * t).sin());
        }
        let low_levels = low.levels();
        let high_levels = high.levels();
        assert!(low_levels[0] > low_levels[6]);
        assert!(high_levels[6] > high_levels[0]);
        assert!(low_levels.iter().all(|level| level.is_finite()));
    }
}
