// Copyright (C) 2026 Boom-Box contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! A channel equalizer is a short cascade of biquads, run independently on
//! the left and right samples so the stereo image stays put.

use serde::de::Deserializer;
use serde::{Deserialize, Serialize};

use crate::biquad::{clamp_frequency, clamp_gain_db, clamp_q, Biquad, FilterKind};

pub const MAX_BANDS: usize = 10;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EqBand {
    pub kind: FilterKind,
    pub frequency_hz: f32,
    pub gain_db: f32,
    pub q: f32,
    pub enabled: bool,
}

impl Default for EqBand {
    fn default() -> Self {
        Self {
            kind: FilterKind::Peak,
            frequency_hz: 1_000.0,
            gain_db: 0.0,
            q: 0.7,
            enabled: true,
        }
    }
}

impl EqBand {
    pub fn sanitized(self) -> Self {
        Self {
            kind: self.kind,
            frequency_hz: clamp_frequency(self.frequency_hz),
            gain_db: clamp_gain_db(self.gain_db),
            q: clamp_q(self.q),
            enabled: self.enabled,
        }
    }
}

/// A short `bands` list in a settings file replaces the first bands and leaves
/// the rest of the flat set in place, so a hand-edited file does not have to
/// repeat all ten bands.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct EqSettings {
    pub enabled: bool,
    pub bands: [EqBand; MAX_BANDS],
}

#[derive(Deserialize)]
struct EqSettingsFile {
    #[serde(default = "eq_enabled_by_default")]
    enabled: bool,
    #[serde(default)]
    bands: Vec<EqBand>,
}

fn eq_enabled_by_default() -> bool {
    true
}

impl<'de> Deserialize<'de> for EqSettings {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let file = EqSettingsFile::deserialize(deserializer)?;
        let mut bands = flat_bands();
        for (slot, band) in bands.iter_mut().zip(file.bands) {
            *slot = band;
        }
        Ok(Self {
            enabled: file.enabled,
            bands,
        })
    }
}

impl Default for EqSettings {
    fn default() -> Self {
        Self::flat()
    }
}

impl EqSettings {
    pub fn flat() -> Self {
        Self {
            enabled: true,
            bands: flat_bands(),
        }
    }

    pub fn bypassed() -> Self {
        Self {
            enabled: false,
            bands: flat_bands(),
        }
    }

    pub fn sanitize(&mut self) {
        for band in &mut self.bands {
            *band = band.sanitized();
        }
    }
}

pub fn flat_bands() -> [EqBand; MAX_BANDS] {
    let peak = |frequency_hz: f32| EqBand {
        kind: FilterKind::Peak,
        frequency_hz,
        gain_db: 0.0,
        q: 1.0,
        enabled: true,
    };
    [
        EqBand {
            kind: FilterKind::LowShelf,
            frequency_hz: 80.0,
            gain_db: 0.0,
            q: 0.7,
            enabled: true,
        },
        peak(160.0),
        peak(320.0),
        peak(640.0),
        peak(1_250.0),
        peak(2_500.0),
        peak(5_000.0),
        peak(8_000.0),
        EqBand {
            kind: FilterKind::HighShelf,
            frequency_hz: 12_000.0,
            gain_db: 0.0,
            q: 0.7,
            enabled: true,
        },
        EqBand {
            kind: FilterKind::HighPass,
            frequency_hz: 40.0,
            gain_db: 0.0,
            q: 0.7,
            enabled: false,
        },
    ]
}

struct BandState {
    settings: EqBand,
    left: Biquad,
    right: Biquad,
}

/// Stereo cascade. Coefficients update when the settings change; filter memory
/// is kept so a small drag on a slider does not click.
pub struct StereoEq {
    enabled: bool,
    bands: [BandState; MAX_BANDS],
}

impl StereoEq {
    pub fn new(sample_rate: f32) -> Self {
        let settings = EqBand::default();
        let designed = Biquad::design(
            settings.kind,
            settings.frequency_hz,
            settings.gain_db,
            settings.q,
            sample_rate,
        );
        let band = BandState {
            settings,
            left: designed,
            right: designed,
        };
        Self {
            enabled: true,
            bands: std::array::from_fn(|_| BandState {
                settings: band.settings,
                left: band.left,
                right: band.right,
            }),
        }
    }

    pub fn set(&mut self, settings: &EqSettings, sample_rate: f32) {
        self.enabled = settings.enabled;
        for (state, band) in self.bands.iter_mut().zip(settings.bands.iter()) {
            let band = band.sanitized();
            if state.settings == band {
                continue;
            }
            let designed = Biquad::design(
                band.kind,
                band.frequency_hz,
                band.gain_db,
                band.q,
                sample_rate,
            );
            state.left.copy_coeffs_from(&designed);
            state.right.copy_coeffs_from(&designed);
            state.settings = band;
        }
    }

    pub fn process_pair(&mut self, mut left: f32, mut right: f32) -> (f32, f32) {
        if !self.enabled {
            return (left, right);
        }
        for band in &mut self.bands {
            if !band.settings.enabled {
                continue;
            }
            left = band.left.process(left);
            right = band.right.process(right);
        }
        (left, right)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::response_db;

    #[test]
    fn flat_settings_have_a_flat_response() {
        let eq = EqSettings::flat();
        for freq in [60.0, 1_000.0, 10_000.0] {
            let db = response_db(&eq, freq, 48_000.0);
            assert!(db.abs() < 0.05, "{freq} Hz is {db} dB, wanted ~0");
        }
    }

    #[test]
    fn disabled_equalizer_reports_zero() {
        let mut eq = EqSettings::flat();
        eq.bands[4].gain_db = 9.0;
        eq.enabled = false;
        assert!(response_db(&eq, 1_250.0, 48_000.0).abs() < 0.001);
    }

    #[test]
    fn a_single_boosted_band_shows_up_in_the_curve() {
        let mut eq = EqSettings::flat();
        eq.bands[4].gain_db = 6.0;
        eq.bands[4].q = 1.2;
        let at = response_db(&eq, eq.bands[4].frequency_hz, 48_000.0);
        assert!((at - 6.0).abs() < 0.15, "center was {at} dB");
    }
}
