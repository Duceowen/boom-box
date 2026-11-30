// Copyright (C) 2026 Boom-Box contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The part of Boom-Box that does not care which operating system it is on.
//!
//! `routing` decides which virtual device an application should be moved to.
//! `mixer` turns the four channel streams plus the microphone into the
//! headphone mix, the stream mix, and the processed microphone.
//! The Linux and Windows backends are responsible for actually talking to
//! the audio system. They call into this crate.

mod mixer;
mod routing;

pub use mixer::{BlockPeaks, DspParams, Mixer, BLOCK_FRAMES};
pub use routing::{
    assigned_channel, is_audio_engine, is_chat_app, is_our_app, leaves_device_alone, plan_moves,
    sink_for, LiveApp, MoveRequest,
};

/// Virtual device names created on Linux. The Windows backend will use the
/// same names once a driver exists, so saved pins do not change meaning.
pub mod devices {
    pub const GAME: &str = "boombox_game";
    pub const CHAT: &str = "boombox_chat";
    pub const MEDIA: &str = "boombox_media";
    pub const AUX: &str = "boombox_aux";
    pub const MIC_SINK: &str = "boombox_mic";
    pub const MIC_SOURCE: &str = "boombox_microphone";
    pub const STREAM_SINK: &str = "boombox_stream";
    pub const STREAM_SOURCE: &str = "boombox_stream_mix";

    pub const CHANNELS: [&str; 4] = [GAME, CHAT, MEDIA, AUX];

    pub const DESCRIPTIONS: [&str; 4] = ["Boom-Box Game", "Boom-Box Chat", "Boom-Box Media", "Boom-Box Aux"];

    pub fn monitor(sink: &str) -> String {
        format!("{sink}.monitor")
    }

    pub fn is_ours(name: &str) -> bool {
        name.starts_with("boombox_")
    }
}

/// Game/chat balance.
///
/// `-1` keeps the game channel and silences chat. `+1` does the opposite.
/// `0` leaves both alone. Media and Aux are not affected.
pub fn balance_gains(balance: f32) -> (f32, f32) {
    let balance = balance.clamp(-1.0, 1.0);
    let game = if balance > 0.0 { 1.0 - balance } else { 1.0 };
    let chat = if balance < 0.0 { 1.0 + balance } else { 1.0 };
    (game, chat)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn balance_endpoints_and_center() {
        let (game, chat) = balance_gains(0.0);
        assert_eq!((game, chat), (1.0, 1.0));
        let (game, chat) = balance_gains(-1.0);
        assert_eq!((game, chat), (1.0, 0.0));
        let (game, chat) = balance_gains(1.0);
        assert_eq!((game, chat), (0.0, 1.0));
        let (game, chat) = balance_gains(0.25);
        assert!((game - 0.75).abs() < 1.0e-5);
        assert!((chat - 1.0).abs() < 1.0e-5);
    }
}
