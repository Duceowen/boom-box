// Copyright (C) 2026 Boom-Box contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! A biquad is a tiny recursive filter: two samples of memory, five coefficients.
//! Every equalizer band in Boom-Box is one of these.

use serde::{Deserialize, Serialize};

/// Which cookbook curve to build.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum FilterKind {
    #[default]
    Peak,
    LowShelf,
    HighShelf,
    LowPass,
    HighPass,
}

impl FilterKind {
    pub fn label(self) -> &'static str {
        match self {
            FilterKind::Peak => "Peak",
            FilterKind::LowShelf => "Low shelf",
            FilterKind::HighShelf => "High shelf",
            FilterKind::LowPass => "Low pass",
            FilterKind::HighPass => "High pass",
        }
    }

    pub fn all() -> [FilterKind; 5] {
        [
            FilterKind::Peak,
            FilterKind::LowShelf,
            FilterKind::HighShelf,
            FilterKind::LowPass,
            FilterKind::HighPass,
        ]
    }
}

/// Direct Form II Transposed biquad. Coefficients normalized so `a0` is 1.
/// State is f64 to avoid quantization/muddiness in low-frequency filters.
#[derive(Clone, Copy, Debug)]
pub struct Biquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    z1: f64,
    z2: f64,
}

impl Biquad {
    pub fn identity() -> Self {
        Self {
            b0: 1.0,
            b1: 0.0,
            b2: 0.0,
            a1: 0.0,
            a2: 0.0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    /// Design coefficients in f64, then store them as f32.
    ///
    /// `gain_db` is ignored for low-pass and high-pass filters. `q` is the
    /// cookbook Q (higher is narrower). Frequencies outside 10 Hz .. Nyquist
    /// are pulled back inside so a bad settings file cannot produce NaNs.
    pub fn design(
        kind: FilterKind,
        frequency_hz: f32,
        gain_db: f32,
        q: f32,
        sample_rate: f32,
    ) -> Self {
        let sr = sample_rate.max(8_000.0) as f64;
        let nyquist = sr * 0.49;
        let freq = (frequency_hz as f64).clamp(10.0, nyquist);
        let q = (q as f64).clamp(0.05, 20.0);
        let gain_db = (gain_db as f64).clamp(-24.0, 24.0);
        let a = 10f64.powf(gain_db / 40.0);
        let omega = 2.0 * std::f64::consts::PI * freq / sr;
        let sn = omega.sin();
        let cs = omega.cos();
        let alpha = sn / (2.0 * q);

        let (b0, b1, b2, a0, a1, a2) = match kind {
            FilterKind::Peak => (
                1.0 + alpha * a,
                -2.0 * cs,
                1.0 - alpha * a,
                1.0 + alpha / a,
                -2.0 * cs,
                1.0 - alpha / a,
            ),
            FilterKind::LowShelf => {
                let sqrt_a = a.sqrt();
                (
                    a * ((a + 1.0) - (a - 1.0) * cs + 2.0 * sqrt_a * alpha),
                    2.0 * a * ((a - 1.0) - (a + 1.0) * cs),
                    a * ((a + 1.0) - (a - 1.0) * cs - 2.0 * sqrt_a * alpha),
                    (a + 1.0) + (a - 1.0) * cs + 2.0 * sqrt_a * alpha,
                    -2.0 * ((a - 1.0) + (a + 1.0) * cs),
                    (a + 1.0) + (a - 1.0) * cs - 2.0 * sqrt_a * alpha,
                )
            }
            FilterKind::HighShelf => {
                let sqrt_a = a.sqrt();
                (
                    a * ((a + 1.0) + (a - 1.0) * cs + 2.0 * sqrt_a * alpha),
                    -2.0 * a * ((a - 1.0) + (a + 1.0) * cs),
                    a * ((a + 1.0) + (a - 1.0) * cs - 2.0 * sqrt_a * alpha),
                    (a + 1.0) - (a - 1.0) * cs + 2.0 * sqrt_a * alpha,
                    2.0 * ((a - 1.0) - (a + 1.0) * cs),
                    (a + 1.0) - (a - 1.0) * cs - 2.0 * sqrt_a * alpha,
                )
            }
            FilterKind::LowPass => (
                (1.0 - cs) / 2.0,
                1.0 - cs,
                (1.0 - cs) / 2.0,
                1.0 + alpha,
                -2.0 * cs,
                1.0 - alpha,
            ),
            FilterKind::HighPass => (
                (1.0 + cs) / 2.0,
                -(1.0 + cs),
                (1.0 + cs) / 2.0,
                1.0 + alpha,
                -2.0 * cs,
                1.0 - alpha,
            ),
        };

        let inv_a0 = 1.0 / a0;
        Self {
            b0: (b0 * inv_a0) as f32,
            b1: (b1 * inv_a0) as f32,
            b2: (b2 * inv_a0) as f32,
            a1: (a1 * inv_a0) as f32,
            a2: (a2 * inv_a0) as f32,
            z1: 0.0,
            z2: 0.0,
        }
    }

    pub fn copy_coeffs_from(&mut self, other: &Biquad) {
        self.b0 = other.b0;
        self.b1 = other.b1;
        self.b2 = other.b2;
        self.a1 = other.a1;
        self.a2 = other.a2;
    }

    pub fn reset(&mut self) {
        self.z1 = 0.0;
        self.z2 = 0.0;
    }

    #[inline]
    pub fn process(&mut self, x: f32) -> f32 {
        let x = x as f64;
        let y = self.b0 as f64 * x + self.z1;
        self.z1 = self.b1 as f64 * x - self.a1 as f64 * y + self.z2;
        self.z2 = self.b2 as f64 * x - self.a2 as f64 * y;
        if self.z1.abs() < 1.0e-30 { self.z1 = 0.0; }
        if self.z2.abs() < 1.0e-30 { self.z2 = 0.0; }
        y as f32
    }

    pub fn process_buffer(&mut self, input: &[f32], output: &mut [f32]) {
        let n = input.len().min(output.len());
        for i in 0..n {
            output[i] = self.process(input[i]);
        }
    }

    /// Magnitude response in dB at `freq_hz`, from the coefficients alone.
    pub fn magnitude_db(&self, freq_hz: f32, sample_rate: f32) -> f32 {
        let w = 2.0 * std::f32::consts::PI * freq_hz / sample_rate;
        let z1_re = w.cos();
        let z1_im = -w.sin();
        let z2_re = z1_re * z1_re - z1_im * z1_im;
        let z2_im = 2.0 * z1_re * z1_im;

        let n_re = self.b0 + self.b1 * z1_re + self.b2 * z2_re;
        let n_im = self.b1 * z1_im + self.b2 * z2_im;
        let d_re = 1.0 + self.a1 * z1_re + self.a2 * z2_re;
        let d_im = self.a1 * z1_im + self.a2 * z2_im;

        let n_mag = (n_re * n_re + n_im * n_im).sqrt();
        let d_mag = (d_re * d_re + d_im * d_im).sqrt().max(1.0e-12);
        20.0 * (n_mag / d_mag).log10()
    }

    /// True when both poles sit strictly inside the unit circle.
    pub fn is_stable(&self) -> bool {
        let a1 = self.a1 as f64;
        let a2 = self.a2 as f64;
        if !a1.is_finite() || !a2.is_finite() {
            return false;
        }
        let disc = a1 * a1 - 4.0 * a2;
        // A hair under 1 is still stable. Very low frequencies sit close to the
        // unit circle on purpose; the margin below is float error, not a real pole
        // outside the circle.
        if disc >= 0.0 {
            let root = disc.sqrt();
            let r1 = (-a1 + root) / 2.0;
            let r2 = (-a1 - root) / 2.0;
            r1.abs() < 1.0 && r2.abs() < 1.0
        } else {
            // Complex conjugate poles: their shared magnitude is sqrt(a2).
            a2 > 0.0 && a2 < 1.0
        }
    }
}

/// Used by the UI so a dragged band cannot go out of range.
pub fn clamp_frequency(frequency_hz: f32) -> f32 {
    frequency_hz.clamp(20.0, 20_000.0)
}

pub fn clamp_q(q: f32) -> f32 {
    q.clamp(0.2, 10.0)
}

pub fn clamp_gain_db(gain_db: f32) -> f32 {
    gain_db.clamp(-18.0, 18.0)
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
    fn zero_decibel_peak_is_unity() {
        let filter = Biquad::design(FilterKind::Peak, 1_000.0, 0.0, 0.7, 48_000.0);
        for freq in [50.0, 1_000.0, 8_000.0] {
            assert_near(filter.magnitude_db(freq, 48_000.0), 0.0, 0.02);
        }
    }

    #[test]
    fn peaking_filter_hits_its_gain_at_the_center_frequency() {
        let filter = Biquad::design(FilterKind::Peak, 1_000.0, 6.0, 1.2, 48_000.0);
        assert_near(filter.magnitude_db(1_000.0, 48_000.0), 6.0, 0.05);
        // A decade below the center, a narrow peak is back near unity.
        assert_near(filter.magnitude_db(100.0, 48_000.0), 0.0, 0.4);
        assert!(filter.is_stable());
    }

    #[test]
    fn peaking_cut_is_the_mirror_of_a_boost() {
        let boost = Biquad::design(FilterKind::Peak, 2_000.0, 8.0, 1.0, 48_000.0);
        let cut = Biquad::design(FilterKind::Peak, 2_000.0, -8.0, 1.0, 48_000.0);
        assert_near(boost.magnitude_db(2_000.0, 48_000.0), 8.0, 0.05);
        assert_near(cut.magnitude_db(2_000.0, 48_000.0), -8.0, 0.05);
    }

    #[test]
    fn low_shelf_lifts_lows_and_leaves_highs_alone() {
        let filter = Biquad::design(FilterKind::LowShelf, 120.0, 6.0, 0.7, 48_000.0);
        assert!(filter.magnitude_db(30.0, 48_000.0) > 5.0);
        assert_near(filter.magnitude_db(8_000.0, 48_000.0), 0.0, 0.4);
        assert!(filter.is_stable());
    }

    #[test]
    fn high_shelf_lifts_highs_and_leaves_lows_alone() {
        let filter = Biquad::design(FilterKind::HighShelf, 8_000.0, 5.0, 0.7, 48_000.0);
        assert!(filter.magnitude_db(16_000.0, 48_000.0) > 3.5);
        assert_near(filter.magnitude_db(100.0, 48_000.0), 0.0, 0.4);
        assert!(filter.is_stable());
    }

    #[test]
    fn high_pass_rejects_low_frequencies() {
        let filter = Biquad::design(FilterKind::HighPass, 200.0, 0.0, 0.7, 48_000.0);
        assert!(filter.magnitude_db(30.0, 48_000.0) < -12.0);
        assert!(filter.magnitude_db(2_000.0, 48_000.0) > -1.0);
    }

    #[test]
    fn processed_sine_matches_the_coefficient_response() {
        let mut filter = Biquad::design(FilterKind::Peak, 1_000.0, 6.0, 1.0, 48_000.0);
        let n = 16_384;
        let freq = 1_000.0;
        let mut input = vec![0.0; n];
        let mut output = vec![0.0; n];
        for i in 0..n {
            let t = i as f32 / 48_000.0;
            input[i] = (2.0 * std::f32::consts::PI * freq * t).sin() * 0.25;
        }
        filter.process_buffer(&input, &mut output);

        let rms = |xs: &[f32]| -> f32 {
            let sum: f32 = xs.iter().map(|s| s * s).sum();
            (sum / xs.len() as f32).sqrt()
        };
        let measured = crate::lin_to_db(rms(&output[4_096..]) / rms(&input[4_096..]));
        let expected = Biquad::design(FilterKind::Peak, 1_000.0, 6.0, 1.0, 48_000.0)
            .magnitude_db(freq, 48_000.0);
        assert_near(measured, expected, 0.25);
    }

    #[test]
    fn filters_stay_stable_across_the_band() {
        let kinds = [
            FilterKind::Peak,
            FilterKind::LowShelf,
            FilterKind::HighShelf,
            FilterKind::LowPass,
            FilterKind::HighPass,
        ];
        for kind in kinds {
            for freq in [30.0, 100.0, 1_000.0, 8_000.0, 18_000.0] {
                for gain in [-12.0, 0.0, 6.0, 12.0] {
                    for q in [0.3, 0.7, 2.0, 8.0] {
                        let filter = Biquad::design(kind, freq, gain, q, 48_000.0);
                        assert!(
                            filter.is_stable(),
                            "{kind:?} at {freq} Hz, {gain} dB, Q {q} is unstable"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn impulse_on_a_flat_peak_comes_back_out() {
        let mut filter = Biquad::design(FilterKind::Peak, 1_000.0, 0.0, 1.0, 48_000.0);
        let mut input = vec![0.0; 64];
        input[0] = 1.0;
        let mut output = vec![0.0; 64];
        filter.process_buffer(&input, &mut output);
        assert_near(output[0], 1.0, 1.0e-5);
        let tail: f32 = output[1..].iter().map(|s| s.abs()).sum();
        assert!(
            tail < 1.0e-4,
            "flat peak leaked energy into the tail: {tail}"
        );
    }
}
