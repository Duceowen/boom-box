// Copyright (C) 2026 BoomBox contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Audio processing used by every channel and by the microphone.
//!
//! Nothing in this crate talks to a sound card. It is ordinary functions on
//! sample buffers, which is why the tests can run without speakers and on a
//! machine that has no audio server at all.
//!
//! The shapes of the equalizer filters follow Robert Bristow-Johnson's
//! Audio EQ Cookbook (the standard biquad formulas used across the industry).

mod biquad;
mod dynamics;
mod echo;
mod eq;
mod headphone;
mod speaker;
mod spectrum;
mod surround;
mod voice;
mod voxlock;

pub use biquad::{Biquad, FilterKind};
pub use dynamics::{AutoLeveler, Compressor, CompressorParams, Gate, GateParams};
pub use echo::AcousticEchoCanceller;
pub use eq::{EqBand, EqSettings, StereoEq, MAX_BANDS};
pub use headphone::{
    BassMode, Crossfeed, HeadphoneChain, HeadphoneParams, HeadsetProfile, LIMITER_LOOKAHEAD,
};
pub use speaker::{EnrollmentInfo, MatchInfo, MatchSource, TargetVoiceGate, PROFILE_LEN as VOICE_PROFILE_LEN};
pub use spectrum::{Spectrum, SPECTRUM_BANDS, SPECTRUM_LABELS};
pub use surround::{SurroundToHeadphones, SURROUND_CHANNELS};
pub use voice::{MicType, VoiceCleaner, VoiceMode, VoiceParams};

/// Samples per second for the whole mixer. PulseAudio resamples if a device
/// is running at a different rate, so the rest of the app can assume this.
pub const SAMPLE_RATE: f32 = 48_000.0;

pub fn db_to_lin(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

pub fn lin_to_db(lin: f32) -> f32 {
    if lin <= 1.0e-8 {
        -160.0
    } else {
        20.0 * lin.log10()
    }
}

/// One-pole smoothing coefficient. `time_sec` is how quickly the value covers
/// about two thirds of the remaining distance. A time of zero snaps immediately.
pub fn smooth_coeff(time_sec: f32, sample_rate: f32) -> f32 {
    if time_sec <= 1.0e-5 || sample_rate <= 0.0 {
        1.0
    } else {
        1.0 - (-1.0 / (time_sec * sample_rate)).exp()
    }
}

/// Combined equalizer response in decibels at `freq_hz`.
///
/// Band responses add in decibels because cascading filters multiplies their
/// gains, and decibels are already a log scale.
pub fn response_db(eq: &EqSettings, freq_hz: f32, sample_rate: f32) -> f32 {
    if !eq.enabled {
        return 0.0;
    }
    let mut db = 0.0;
    for band in &eq.bands {
        if !band.enabled {
            continue;
        }
        let filter = Biquad::design(
            band.kind,
            band.frequency_hz,
            band.gain_db,
            band.q,
            sample_rate,
        );
        db += filter.magnitude_db(freq_hz, sample_rate);
    }
    db
}
