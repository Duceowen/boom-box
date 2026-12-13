// Copyright (C) 2026 BoomBox contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use boombox_config::{Config, Pin, RouteTarget};
use boombox_engine::DspParams;

use crate::Snapshot;

pub struct Session;

impl Session {
    pub fn start(_config: &Config) -> Result<Self, String> {
        Err("Boom-Box does not have an audio backend for this operating system yet.".into())
    }

    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            apps: Vec::new(),
            outputs: Vec::new(),
            inputs: Vec::new(),
            channel_peaks: [0.0; 4],
            channel_in_peaks: [0.0; 4],
            channel_post_peaks: [0.0; 4],
            mic_peak: 0.0,
            mic_rms: 0.0,
            headphone_peak: 0.0,
            status: "Unsupported system".into(),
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
            saved_console: String::new(),
            saved_multimedia: String::new(),
            saved_comms_playback: String::new(),
            saved_comms_capture: String::new(),
            saved_capture: String::new(),
            virtual_status: String::new(),
        }
    }

    pub fn set_dsp(&self, _params: DspParams) {}
    pub fn set_target_profile(&self, _profile: &[f32]) {}
    pub fn start_target_enrollment(&self) {}
    pub fn cancel_target_enrollment(&self) {}

    pub fn take_target_enrollment(&self) -> Option<Result<Vec<f32>, String>> {
        None
    }
    pub fn set_routing(&self, _pins: &[Pin], _route_unassigned: bool) {}
    pub fn set_devices(&self, _output: &str, _input: &str) {}
    pub fn assign(&self, _index: u32, _target: RouteTarget) {}

    pub fn set_host_options(&self, _options: &crate::HostOptions) {}
}

pub fn set_start_on_login(_enabled: bool) -> Result<(), String> {
    Err("Opening on login is not implemented for this operating system.".into())
}
