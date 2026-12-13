// Copyright (C) 2026 BoomBox contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use boombox_config::SidetoneSource;
use boombox_engine::LiveApp;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioDevice {
    pub name: String,
    pub description: String,
}

#[derive(Clone, Debug)]
pub struct Snapshot {
    pub apps: Vec<LiveApp>,
    pub outputs: Vec<AudioDevice>,
    pub inputs: Vec<AudioDevice>,
    pub channel_peaks: [f32; 4],
    pub channel_in_peaks: [f32; 4],
    pub channel_post_peaks: [f32; 4],
    pub mic_peak: f32,
    pub mic_rms: f32,
    /// Microphone level before the voice model, for the input meter.
    pub mic_in_peak: f32,
    pub mic_in_rms: f32,
    /// Level of the signal currently feeding the headset sidetone.
    pub sidetone_peak: f32,
    pub sidetone_rms: f32,
    pub aec_ref_peak: f32,
    pub aec_ref_rms: f32,
    pub aec_residual_peak: f32,
    pub aec_residual_rms: f32,
    pub aec_lag: u32,
    pub aec_frozen: bool,
    pub mic_spectrum: [f32; 10],
    pub sidetone_spectrum: [f32; 10],
    pub headphone_peak: f32,
    pub status: String,
    pub target_status: String,
    pub enroll_active: bool,
    /// Speech heard while enrolling, and how much is needed (ms).
    pub enroll_speech_ms: u32,
    pub enroll_needed_ms: u32,
    /// Enough speech was heard; the profile is being built.
    pub enroll_checking: bool,
    /// My voice, live: how open the microphone is (0 to 1), what decides
    /// (oombox_dsp::MatchSource::to_u8), and whether someone is talking.
    pub target_open: f32,
    pub target_source: u8,
    pub target_speaking: bool,
    pub enroll_elapsed_ms: u32,
    pub enroll_peak: f32,
    pub warning: Option<String>,
    /// Boom-Box's own devices: empty when off, else how they are doing.
    pub virtual_status: String,
    /// Devices Windows was using before BoomBox changed the defaults. Empty until
    /// that happens.
    pub saved_console: String,
    pub saved_multimedia: String,
    pub saved_comms_playback: String,
    pub saved_comms_capture: String,
    pub saved_capture: String,
}

impl Default for Snapshot {
    fn default() -> Self {
        Self {
            apps: Vec::new(),
            outputs: Vec::new(),
            inputs: Vec::new(),
            channel_peaks: [0.0; 4],
            channel_in_peaks: [0.0; 4],
            channel_post_peaks: [0.0; 4],
            mic_peak: 0.0,
            mic_rms: 0.0,
            mic_in_peak: 0.0,
            mic_in_rms: 0.0,
            sidetone_peak: 0.0,
            sidetone_rms: 0.0,
            aec_ref_peak: 0.0,
            aec_ref_rms: 0.0,
            aec_residual_peak: 0.0,
            aec_residual_rms: 0.0,
            aec_lag: 0,
            aec_frozen: false,
            mic_spectrum: [0.0; 10],
            sidetone_spectrum: [0.0; 10],
            headphone_peak: 0.0,
            status: String::new(),
            target_status: String::new(),
            enroll_active: false,
            enroll_speech_ms: 0,
            enroll_needed_ms: 0,
            enroll_checking: false,
            target_open: 1.0,
            target_source: 0,
            target_speaking: false,
            enroll_elapsed_ms: 0,
            enroll_peak: 0.0,
            warning: None,
            virtual_status: String::new(),
            saved_console: String::new(),
            saved_multimedia: String::new(),
            saved_comms_playback: String::new(),
            saved_comms_capture: String::new(),
            saved_capture: String::new(),
        }
    }
}

/// Windows-only choices the window pushes to the audio thread.
#[derive(Clone, Debug)]
pub struct HostOptions {
    pub silence_apps: bool,
    pub park_device: String,
    pub mic_cable: String,
    pub make_default: bool,
    /// Play the cleaned microphone into the headphones. Off, because that is an echo.
    pub monitor_mic: bool,
    pub sidetone_volume: f32,
    /// Raw is diagnostic, Ambient cancels headset echo, Cleaned monitors the
    /// processed microphone feed that other apps hear.
    pub sidetone_source: SidetoneSource,
    pub ambient_threshold_db: f32,
    pub ambient_range_db: f32,
    /// Device the sidetone plays into. Empty, or the same as the playback device,
    /// mixes the sidetone into the headphones instead.
    pub sidetone_output: String,
    /// Windows: the playback device the stream mix is played into. Empty: none.
    pub stream_device: String,
    pub force_ignore_echo: bool,
    /// Playback device BoomBox is using. Empty means the current Windows default.
    pub playback_id: String,
    /// Communications playback. Empty means the same device as playback.
    pub comms_playback_id: String,
    /// Communications microphone. Empty leaves that default alone.
    pub comms_capture_id: String,
    pub saved_console: String,
    pub saved_multimedia: String,
    pub saved_comms_playback: String,
    pub saved_comms_capture: String,
    pub saved_capture: String,
    /// Per-channel playback device. Empty means the headphones.
    pub channel_outputs: [String; 4],
    /// Run Boom-Box's own devices (needs usbip-win2).
    pub virtual_devices: bool,
    /// 3D headphone surround for 7.1 played into Boom-Box Game.
    pub game_surround: bool,
}

impl Default for HostOptions {
    fn default() -> Self {
        Self {
            silence_apps: false,
            park_device: String::new(),
            mic_cable: String::new(),
            make_default: false,
            monitor_mic: false,
            sidetone_volume: 0.0,
            sidetone_source: SidetoneSource::Raw,
            ambient_threshold_db: -42.0,
            ambient_range_db: -18.0,
            sidetone_output: String::new(),
            stream_device: String::new(),
            force_ignore_echo: false,
            playback_id: String::new(),
            comms_playback_id: String::new(),
            comms_capture_id: String::new(),
            saved_console: String::new(),
            saved_multimedia: String::new(),
            saved_comms_playback: String::new(),
            saved_comms_capture: String::new(),
            saved_capture: String::new(),
            channel_outputs: std::array::from_fn(|_| String::new()),
            virtual_devices: false,
            game_surround: true,
        }
    }
}

pub fn load_f32(bits: u32) -> f32 {
    f32::from_bits(bits)
}

pub fn store_f32(value: f32) -> u32 {
    value.to_bits()
}
