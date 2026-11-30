// Copyright (C) 2026 Boom-Box contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! A small spectral noise suppressor.
//!
//! This is not a neural denoiser. It learns a per-frequency noise level and
//! turns those frequencies down when they are no louder than that noise.
//! A tone that sits well above the noise is left alone. The goal is a cheap,
//! offline, allocation-free block that runs inside the microphone path.

use rustfft::num_complex::Complex;
use rustfft::{Fft, FftPlanner};
use serde::{Deserialize, Serialize};

const FFT_SIZE: usize = 512;
const HOP: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SuppressorParams {
    pub enabled: bool,
    /// 0 leaves the signal alone. 1 applies the full estimated reduction.
    pub amount: f32,
}

impl Default for SuppressorParams {
    fn default() -> Self {
        Self {
            enabled: true,
            amount: 0.6,
        }
    }
}

/// Gain applied to one frequency bin.
///
/// `floor` is the lowest gain we will use, so a noisy bin is turned down
/// rather than deleted. Deleting bins sounds like bubbling water.
pub fn bin_gain(magnitude: f32, noise: f32, amount: f32, floor: f32) -> f32 {
    if amount <= 0.0 {
        return 1.0;
    }
    if magnitude <= 1.0e-8 {
        return floor.clamp(0.0, 1.0);
    }
    let ratio = (noise / magnitude).clamp(0.0, 4.0);
    (1.0 - amount * ratio).clamp(floor.clamp(0.0, 1.0), 1.0)
}

pub struct Suppressor {
    window: Vec<f32>,
    hist: Vec<f32>,
    ola: Vec<f32>,
    spectrum: Vec<Complex<f32>>,
    scratch: Vec<Complex<f32>>,
    noise: Vec<f32>,
    forward: std::sync::Arc<dyn Fft<f32>>,
    inverse: std::sync::Arc<dyn Fft<f32>>,
    amount: f32,
    enabled: bool,
    frames_seen: u32,
    floor: f32,
}

impl Suppressor {
    pub fn new() -> Self {
        let mut planner = FftPlanner::<f32>::new();
        let forward = planner.plan_fft_forward(FFT_SIZE);
        let inverse = planner.plan_fft_inverse(FFT_SIZE);
        let scratch_len = forward
            .get_inplace_scratch_len()
            .max(inverse.get_inplace_scratch_len());

        // Square-root Hann window. Applying it on the way in and on the way out
        // makes a 50% overlap reconstruct the original signal when every bin
        // gain is 1. (A plain Hann would be squared and would not sum to 1.)
        let mut window = vec![0.0; FFT_SIZE];
        for (i, sample) in window.iter_mut().enumerate() {
            let hann =
                0.5 * (1.0 - (2.0 * std::f32::consts::PI * i as f32 / FFT_SIZE as f32).cos());
            *sample = hann.sqrt();
        }

        Self {
            window,
            hist: vec![0.0; FFT_SIZE],
            ola: vec![0.0; FFT_SIZE],
            spectrum: vec![Complex::new(0.0, 0.0); FFT_SIZE],
            scratch: vec![Complex::new(0.0, 0.0); scratch_len],
            noise: vec![0.0; FFT_SIZE / 2 + 1],
            forward,
            inverse,
            amount: SuppressorParams::default().amount,
            enabled: true,
            frames_seen: 0,
            floor: 0.12,
        }
    }

    pub fn set(&mut self, params: &SuppressorParams) {
        self.enabled = params.enabled;
        self.amount = if params.enabled {
            params.amount.clamp(0.0, 1.0)
        } else {
            0.0
        };
    }

    pub fn hop() -> usize {
        HOP
    }

    /// Process exactly one hop of mono samples. Output has the same length.
    ///
    /// The block adds a short delay (one hop). Callers that need the microphone
    /// to stay aligned always call this, even when the amount is zero.
    pub fn process(&mut self, input: &[f32], output: &mut [f32]) {
        assert_eq!(input.len(), HOP, "suppressor hop size is fixed");
        assert_eq!(output.len(), HOP);

        self.hist.copy_within(HOP.., 0);
        self.hist[FFT_SIZE - HOP..].copy_from_slice(input);

        let rms = (input.iter().map(|s| s * s).sum::<f32>() / HOP as f32).sqrt();
        let quiet = rms < 0.02;

        for i in 0..FFT_SIZE {
            self.spectrum[i] = Complex::new(self.hist[i] * self.window[i], 0.0);
        }
        self.forward
            .process_with_scratch(&mut self.spectrum, &mut self.scratch);

        let bins = FFT_SIZE / 2;
        let amount = self.amount;
        let floor = self.floor;
        for k in 0..=bins {
            let mag = self.spectrum[k].norm();
            self.track_noise(k, mag, quiet);
            let gain = bin_gain(mag, self.noise[k], amount, floor);
            self.spectrum[k] *= gain;
            if k != 0 && k != bins {
                self.spectrum[FFT_SIZE - k] *= gain;
            }
        }

        self.inverse
            .process_with_scratch(&mut self.spectrum, &mut self.scratch);
        let norm = 1.0 / FFT_SIZE as f32;
        for i in 0..FFT_SIZE {
            self.ola[i] += self.spectrum[i].re * norm * self.window[i];
        }

        output.copy_from_slice(&self.ola[..HOP]);
        self.ola.copy_within(HOP.., 0);
        for sample in &mut self.ola[FFT_SIZE - HOP..] {
            *sample = 0.0;
        }
        self.frames_seen = self.frames_seen.saturating_add(1);
    }

    fn track_noise(&mut self, bin: usize, magnitude: f32, quiet: bool) {
        let current = self.noise[bin];
        // The first quarter-second follows the signal quickly so startup is not
        // a second of untouched hiss. After that, the estimate falls quickly
        // when a bin gets quieter and rises very slowly, so speech does not
        // become the new "noise".
        let alpha = if self.frames_seen < 30 {
            0.35
        } else if quiet || magnitude < current {
            0.15
        } else {
            0.004
        };
        self.noise[bin] = current + alpha * (magnitude - current);
    }
}

impl Default for Suppressor {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bin_gain_turns_noise_down_and_keeps_a_loud_tone() {
        assert!((bin_gain(1.0, 0.0, 1.0, 0.1) - 1.0).abs() < 1.0e-5);
        assert!((bin_gain(0.2, 0.1, 1.0, 0.0) - 0.5).abs() < 1.0e-5);
        let buried = bin_gain(0.1, 0.1, 1.0, 0.2);
        assert!((buried - 0.2).abs() < 1.0e-5);
        assert!((bin_gain(0.1, 1.0, 0.0, 0.2) - 1.0).abs() < 1.0e-5);
    }

    fn lcg(state: &mut u32) -> f32 {
        *state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        ((*state >> 8) as f32 / (1 << 24) as f32) * 2.0 - 1.0
    }

    fn render(suppressor: &mut Suppressor, input: &[f32]) -> Vec<f32> {
        assert!(input.len() % HOP == 0);
        let mut output = vec![0.0; input.len()];
        for (chunk_in, chunk_out) in input.chunks(HOP).zip(output.chunks_mut(HOP)) {
            suppressor.process(chunk_in, chunk_out);
        }
        output
    }

    fn best_alignment_error(input: &[f32], output: &[f32]) -> (usize, f32) {
        let mut best = (0, f32::MAX);
        // Skip the startup, where the overlap-add buffer is still filling.
        let start = FFT_SIZE * 2;
        let span = 4_000;
        for delay in 0..FFT_SIZE {
            if start + span + delay > input.len() {
                continue;
            }
            let mut err = 0.0;
            for i in start..start + span {
                let diff = input[i] - output[i + delay];
                err += diff * diff;
            }
            let mean = err / span as f32;
            if mean < best.1 {
                best = (delay, mean);
            }
        }
        best
    }

    #[test]
    fn zero_amount_reconstructs_a_sine() {
        let mut suppressor = Suppressor::new();
        suppressor.set(&SuppressorParams {
            enabled: false,
            amount: 0.0,
        });
        let n = HOP * 128;
        let mut input = vec![0.0; n];
        for i in 0..n {
            let t = i as f32 / 48_000.0;
            input[i] = (2.0 * std::f32::consts::PI * 440.0 * t).sin() * 0.4;
        }
        let output = render(&mut suppressor, &input);
        let (delay, err) = best_alignment_error(&input, &output);
        assert!(
            err < 1.0e-4,
            "reconstruction error {err} at delay {delay} is too high"
        );
    }

    #[test]
    fn suppressor_lowers_noise_and_keeps_a_tone() {
        let mut suppressor = Suppressor::new();
        suppressor.set(&SuppressorParams {
            enabled: true,
            amount: 1.0,
        });

        let mut state = 0x1234_5678u32;
        let noise_amp = 0.02;
        let section = HOP * 64;
        let n = section * 3;
        let mut noise = vec![0.0; n];
        for sample in &mut noise {
            *sample = lcg(&mut state) * noise_amp;
        }

        // Learn on noise alone, then continue with the same kind of noise.
        let learned = render(&mut suppressor, &noise[..section]);
        let noise_out = render(&mut suppressor, &noise[section..section * 2]);

        let rms = |xs: &[f32]| -> f32 {
            let sum: f32 = xs.iter().map(|s| s * s).sum();
            (sum / xs.len() as f32).sqrt()
        };
        let noise_in_rms = rms(&noise[section..section * 2]);
        let noise_out_rms = rms(&noise_out[2_048..]);
        assert!(
            noise_out_rms < noise_in_rms * 0.55,
            "noise rms {noise_out_rms} vs input {noise_in_rms} (learn tail {})",
            rms(&learned[2_048..])
        );

        let mut mixed = noise[section * 2..].to_vec();
        for (i, sample) in mixed.iter_mut().enumerate() {
            let t = i as f32 / 48_000.0;
            *sample += (2.0 * std::f32::consts::PI * 1_000.0 * t).sin() * 0.4;
        }
        let tone_out = render(&mut suppressor, &mixed);
        let tone_rms = rms(&tone_out[2_048..]);
        // The sine alone is about 0.4 / sqrt(2) ≈ 0.28. It should survive.
        assert!(tone_rms > 0.2, "tone was damaged, output rms {tone_rms}");
    }
}
