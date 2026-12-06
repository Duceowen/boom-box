//! Key-click suppressor.
//!
//! A key press is a short burst of high-frequency energy that arrives far
//! faster than speech builds. This watches the high band, and when it jumps
//! well above its own recent level it turns the signal down for a few
//! milliseconds. The audio is delayed by a few milliseconds so the dip starts
//! before the click does.

use std::collections::VecDeque;

const DELAY_MS: f32 = 3.0;
/// The high band starts here. Vowels carry little energy above it.
const HF_CORNER_HZ: f32 = 2500.0;
/// The burst must beat the recent average by this factor.
const JUMP_RATIO: f32 = 7.0;
/// Absolute floor so hiss never triggers it.
const FLOOR: f32 = 0.004;
const HOLD_MS: f32 = 9.0;
const DIP_GAIN: f32 = 0.3;

pub struct Declick {
    delay: VecDeque<f32>,
    low: f32,
    low_b: f32,
    low_coeff: f32,
    fast: f32,
    fast_attack: f32,
    fast_release: f32,
    slow: f32,
    slow_coeff: f32,
    hold_left: u32,
    hold_samples: u32,
    gain: f32,
    attack: f32,
    release: f32,
}

fn coeff(ms: f32, rate: f32) -> f32 {
    1.0 - (-1.0 / (ms * 0.001 * rate)).exp()
}

impl Declick {
    pub fn new(rate: f32) -> Self {
        let delay_samples = (DELAY_MS * 0.001 * rate) as usize;
        Self {
            delay: std::iter::repeat(0.0).take(delay_samples).collect(),
            low: 0.0,
            low_b: 0.0,
            low_coeff: 1.0 - (-2.0 * std::f32::consts::PI * HF_CORNER_HZ / rate).exp(),
            fast: 0.0,
            fast_attack: coeff(0.4, rate),
            fast_release: coeff(5.0, rate),
            slow: 0.0,
            slow_coeff: coeff(40.0, rate),
            hold_left: 0,
            hold_samples: (HOLD_MS * 0.001 * rate) as u32,
            gain: 1.0,
            attack: coeff(0.6, rate),
            release: coeff(14.0, rate),
        }
    }

    /// Strength 0 leaves the audio alone; 1 applies the full dip.
    pub fn process(&mut self, sample: f32, strength: f32) -> f32 {
        let sample = if sample.is_finite() { sample } else { 0.0 };
        self.low += (sample - self.low) * self.low_coeff;
        let stage = sample - self.low;
        self.low_b += (stage - self.low_b) * self.low_coeff;
        let high = (stage - self.low_b).abs();
        let fast_coeff = if high > self.fast {
            self.fast_attack
        } else {
            self.fast_release
        };
        self.fast += (high - self.fast) * fast_coeff;
        if self.fast > FLOOR && self.fast > self.slow * JUMP_RATIO {
            self.hold_left = self.hold_samples;
        }
        // The average moves slowly and cannot be pulled up fast by a burst, so a
        // click does not raise the bar for the next one. It still follows speech.
        let capped = self.fast.min(self.slow * 3.0 + 1e-4);
        self.slow += (capped - self.slow) * self.slow_coeff;
        let dip = DIP_GAIN + (1.0 - DIP_GAIN) * (1.0 - strength.clamp(0.0, 1.0));
        let target = if self.hold_left > 0 {
            self.hold_left -= 1;
            dip
        } else {
            1.0
        };
        let c = if target < self.gain {
            self.attack
        } else {
            self.release
        };
        self.gain += (target - self.gain) * c;
        self.delay.push_back(sample);
        let out = self.delay.pop_front().unwrap_or(0.0);
        out * self.gain
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn voice(n: usize, rate: f32) -> Vec<f32> {
        (0..n)
            .map(|i| {
                let t = i as f32 / rate;
                let mut s = 0.0;
                for h in 1..=12 {
                    s += (2.0 * std::f32::consts::PI * 140.0 * h as f32 * t).sin() / h as f32;
                }
                0.08 * s
            })
            .collect()
    }

    fn click(buf: &mut [f32], at: usize) {
        let mut seed = 12345u32;
        for k in 0..600 {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let noise = (seed >> 9) as f32 / 4194304.0 - 1.0;
            buf[at + k] += 0.25 * noise * (-(k as f32) / 120.0).exp();
        }
    }

    fn rms(x: &[f32]) -> f32 {
        (x.iter().map(|v| v * v).sum::<f32>() / x.len() as f32).sqrt()
    }

    #[test]
    fn a_click_is_turned_down_and_voice_is_not() {
        let rate = 48_000.0;
        let mut input = voice(48_000, rate);
        click(&mut input, 20_000);
        let clean = voice(48_000, rate);
        let mut d = Declick::new(48_000.0);
        let out: Vec<f32> = input.iter().map(|s| d.process(*s, 1.0)).collect();
        let delay = (DELAY_MS * 0.001 * rate) as usize;
        let burst_in = rms(&input[20_000..20_600])
            / rms(&clean[20_000..20_600]);
        let burst_out = rms(&out[20_000 + delay..20_600 + delay])
            / rms(&clean[20_000..20_600]);
        assert!(burst_out < burst_in * 0.6, "{burst_in} -> {burst_out}");
        // Voice away from the click passes at nearly the same level.
        let a = rms(&out[40_000 + delay..46_000 + delay]);
        let b = rms(&clean[40_000..46_000]);
        assert!((a / b - 1.0).abs() < 0.03, "{a} vs {b}");
    }

    #[test]
    fn strength_zero_only_delays() {
        let mut input = voice(9_600, 48_000.0);
        click(&mut input, 4_000);
        let mut d = Declick::new(48_000.0);
        let out: Vec<f32> = input.iter().map(|s| d.process(*s, 0.0)).collect();
        let delay = (DELAY_MS * 0.001 * 48_000.0) as usize;
        for i in 0..input.len() - delay {
            assert!((out[i + delay] - input[i]).abs() < 1e-5);
        }
    }
}
