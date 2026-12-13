// Copyright (C) 2026 BoomBox contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! BoomBox's settings live in one JSON file on disk.
//!
//! There is no account and no network call. The file is pretty-printed so a
//! person can open it in a text editor. Writes go to a temporary file in the
//! same folder and then replace the real file, so a crash mid-save cannot
//! leave a half-written config behind.

use std::fs;
use std::path::{Path, PathBuf};

use boombox_dsp::{CompressorParams, EqBand, EqSettings, GateParams, HeadphoneParams, VoiceParams, MAX_BANDS};
use serde::de::Deserializer;
use serde::{Deserialize, Serialize};

pub const CONFIG_VERSION: u32 = 7;

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("could not read {path}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("could not parse {path}: {source}")]
    Parse {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error("could not save {path}: {source}")]
    Write {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// Where a remembered application should play.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteTarget {
    Game,
    Chat,
    Media,
    Aux,
    /// The real output device, skipping the mixer channels.
    Direct,
}

/// Where the headset sidetone comes from.
///
/// Raw is the default: a clean copy of the microphone that never sees the
/// voice model, gate, compressor, or target-speaker processing. Cleaned is
/// kept for people who deliberately want to monitor the Discord feed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SidetoneSource {
    /// Diagnostic only: no echo cancellation.
    #[default]
    Raw,
    /// Ambient awareness with acoustic echo cancellation and gentle filtering.
    Ambient,
    /// The processed microphone feed that other apps hear.
    Cleaned,
}

impl RouteTarget {
    pub const CHANNELS: [RouteTarget; 4] = [
        RouteTarget::Game,
        RouteTarget::Chat,
        RouteTarget::Media,
        RouteTarget::Aux,
    ];

    pub fn index(self) -> Option<usize> {
        match self {
            RouteTarget::Game => Some(0),
            RouteTarget::Chat => Some(1),
            RouteTarget::Media => Some(2),
            RouteTarget::Aux => Some(3),
            RouteTarget::Direct => None,
        }
    }

    pub fn from_index(index: usize) -> Option<Self> {
        Self::CHANNELS.get(index).copied()
    }

    pub fn label(self) -> &'static str {
        match self {
            RouteTarget::Game => "Game",
            RouteTarget::Chat => "Chat",
            RouteTarget::Media => "Media",
            RouteTarget::Aux => "Aux",
            RouteTarget::Direct => "Direct",
        }
    }
}

fn default_leave_device() -> bool {
    true
}

/// An application BoomBox should send to the same place every time it shows up.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pin {
    /// Lower-case process name, or the application label when the process name
    /// is missing. Matching is case-insensitive.
    pub match_key: String,
    pub label: String,
    pub target: RouteTarget,
    /// When true, BoomBox captures the program but does not change the device
    /// that program chose for itself. Call apps start this way.
    #[serde(default = "default_leave_device")]
    pub leave_device: bool,
    /// Who cleans this app's microphone. "app" means the app does it. "boombox" means
    /// the person will point the app at BoomBox's cleaned mic. Call apps start as "app".
    #[serde(default = "default_mic_cleaner")]
    pub mic_cleaner: String,
}

fn default_mic_cleaner() -> String {
    "app".to_string()
}

fn default_true() -> bool {
    true
}

fn default_windows_make_default() -> bool {
    true
}

fn default_ambient_threshold() -> f32 {
    -42.0
}

fn default_ambient_range() -> f32 {
    -18.0
}

/// Cleanup applied to audio you hear (far end), before EQ and fader.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct IncomingCleanupConfig {
    pub enabled: bool,
    pub highpass: bool,
    pub lowpass_hz: f32,
    pub gate: GateParams,
    pub compressor: CompressorParams,
}

impl Default for IncomingCleanupConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            highpass: true,
            lowpass_hz: 14_000.0,
            gate: GateParams {
                enabled: true,
                threshold_db: -52.0,
                range_db: -18.0,
                attack_ms: 5.0,
                hold_ms: 120.0,
                release_ms: 200.0,
                hysteresis_db: 8.0,
            },
            compressor: CompressorParams::clean(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChannelConfig {
    pub volume: f32,
    pub muted: bool,
    pub eq: EqSettings,
    /// Empty means this channel plays on the headphones. Otherwise an output device id.
    #[serde(default)]
    pub output_device: String,
    /// Game only: pull the program's average level toward a steady loudness.
    /// Missing in older files, so it defaults on; sanitize turns it off on
    /// every channel except Game.
    #[serde(default = "default_true")]
    pub auto_level: bool,
    /// Media and Aux: duck a little while somebody is talking on Chat.
    #[serde(default)]
    pub background_mode: bool,
    /// Optional cleanup for audio coming from other people.
    #[serde(default)]
    pub cleanup: IncomingCleanupConfig,
}

impl Default for ChannelConfig {
    fn default() -> Self {
        Self {
            volume: 1.0,
            muted: false,
            eq: EqSettings::flat(),
            output_device: String::new(),
            auto_level: true,
            background_mode: false,
            cleanup: IncomingCleanupConfig::default(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MicConfig {
    pub volume: f32,
    pub muted: bool,
    pub gate: GateParams,
    pub voice: VoiceParams,
    pub mic_type: boombox_dsp::MicType,
    pub voice_profile: Vec<f32>,
    /// True when a saved profile exists but cannot currently be used.
    #[serde(default)]
    pub voice_profile_invalid: bool,
    pub compressor: CompressorParams,
    pub eq: EqSettings,
    /// 80 Hz high-pass in front of the voice. Part of the Clean preset.
    #[serde(default = "default_leave_device")]
    pub highpass: bool,
    /// Where the high-pass cuts, in Hz. Lower keeps more of the voice's body.
    #[serde(default = "default_highpass_hz")]
    pub highpass_hz: f32,
    /// Extra gain on the raw microphone, in dB, before cleaning and sidetone.
    /// Quiet headsets need it. Zero leaves the signal alone.
    #[serde(default)]
    pub input_gain_db: f32,
    /// Gentle low shelf near 120 Hz that restores the bass a close mic picks up,
    /// so a far voice sounds thinner next to it. Off by default.
    #[serde(default)]
    pub proximity_boost: bool,
    /// Lifts a quiet microphone toward a steady speech level even with no
    /// cleaning on. Off by default.
    #[serde(default)]
    pub auto_level: bool,
}

fn default_highpass_hz() -> f32 {
    100.0
}

impl Default for MicConfig {
    fn default() -> Self {
        Self {
            volume: 1.0,
            muted: false,
            gate: GateParams::default(),
            voice: VoiceParams::default(),
            mic_type: boombox_dsp::MicType::Unknown,
            voice_profile: Vec::new(),
            voice_profile_invalid: false,
            compressor: CompressorParams::default(),
            eq: EqSettings::flat(),
            highpass: true,
            highpass_hz: 100.0,
            input_gain_db: 0.0,
            proximity_boost: false,
            auto_level: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub version: u32,
    /// Pulse/PipeWire sink name. Empty means "whatever was the output when Boom-Box started".
    pub output_device: String,
    /// Pulse/PipeWire source name. Empty means the system default microphone.
    pub input_device: String,
    pub master_volume: f32,
    /// Mute the headphone mix without losing the master fader position.
    #[serde(default)]
    pub master_muted: bool,
    /// -1 is all game, 0 is even, +1 is all chat.
    pub balance: f32,
    pub route_unassigned_to_game: bool,
    pub stream_mix: bool,
    /// When false, the game/chat balance only affects the headphones.
    pub apply_balance_to_stream: bool,
    pub start_on_login: bool,
    /// Theme file id, for example "default" or "finland".
    pub theme_id: String,
    /// Empty means "use the system language". Otherwise a locale id such as "es-MX".
    pub locale: String,
    /// Allow channel/master/mic volume above 100% up to 150%.
    #[serde(default)]
    pub allow_volume_over_100: bool,
    /// Windows: mute each program's own playback so the headset hears BoomBox's mix.
    /// Ignored on Linux, where programs already play into the virtual channels.
    /// Off unless the person turns it on. The first build turned it on for
    /// everyone, and muting the session also muted the capture.
    pub silence_apps: bool,
    /// True after the person toggles the mute checkbox. Keeps the migration
    /// above from undoing that choice on the next launch.
    #[serde(default)]
    pub silence_chosen: bool,
    /// Remembered Windows default devices, so quit can put them back.
    #[serde(default = "default_windows_make_default")]
    pub windows_make_default: bool,
    /// Hear your own cleaned microphone in the headphones. Off: that is an echo.
    #[serde(default)]
    pub monitor_mic: bool,
    #[serde(default)]
    pub sidetone_volume: f32,
    /// Raw sidetone is always-on and independent of voice cleanup.
    #[serde(default)]
    pub sidetone_source: SidetoneSource,
    /// Ambient near-field gate. Higher threshold means a tighter bubble.
    #[serde(default = "default_ambient_threshold")]
    pub ambient_threshold_db: f32,
    /// How much distant sound is attenuated below the threshold.
    #[serde(default = "default_ambient_range")]
    pub ambient_range_db: f32,
    #[serde(default)]
    pub saved_console: String,
    #[serde(default)]
    pub saved_multimedia: String,
    #[serde(default)]
    pub saved_comms_playback: String,
    #[serde(default)]
    pub saved_comms_capture: String,
    /// The default microphone (not the communications one) before Boom-Box
    /// pointed it at the virtual microphone cable.
    #[serde(default)]
    pub saved_capture: String,
    /// Set once the person picks headphones themselves, so we stop correcting
    /// a voice-side default.
    #[serde(default)]
    pub output_chosen: bool,
    /// The first-run guide has been finished or skipped.
    #[serde(default)]
    pub setup_done: bool,
    /// The person picked a silent sink, or turned it off on purpose.
    #[serde(default)]
    pub sink_chosen: bool,
    /// Detected game executable stems/keys from installed launchers.
    #[serde(default)]
    pub known_games: Vec<String>,
    /// Closing the window quits BoomBox. Set true to keep it running in the taskbar.
    #[serde(default)]
    pub minimize_on_close: bool,
    /// Force bypass mic monitoring/processed mic routing for emergency echo debugging.
    #[serde(default)]
    pub force_ignore_echo: bool,
    /// Windows: move managed programs onto this output device id (a user-installed cable).
    pub windows_park_device: String,
    /// Windows: play the cleaned microphone into this output (the playback side of a cable).
    pub windows_mic_cable: String,
    /// Windows: run Boom-Box's own devices (Game, Chat, Media, Aux, Silent,
    /// Mic and Stream). Needs usbip-win2.
    #[serde(default)]
    pub windows_virtual_devices: bool,
    /// Windows: turn 7.1 played into Boom-Box Game into 3D sound for
    /// headphones. Off: a plain fold-down to stereo.
    #[serde(default = "default_true")]
    pub windows_game_surround: bool,
    #[serde(deserialize_with = "deserialize_channels")]
    pub channels: [ChannelConfig; 4],
    pub pins: Vec<Pin>,
    pub mic: MicConfig,
    /// Headset correction, bass control and crossfeed for what you hear.
    #[serde(default)]
    pub headphones: HeadphoneParams,
    /// What goes into the stream mix (Streamer Mode), and how loud.
    #[serde(default)]
    pub stream: StreamConfig,
}

/// The stream mix: what a streaming program hears when it captures
/// Boom-Box's stream output instead of the whole desktop. Separate levels
/// from the headphones, and each source can be left off entirely, so music
/// or a video playing for you does not end up on stream.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StreamConfig {
    /// Overall stream level. The headphone master does not touch the stream.
    pub master: f32,
    /// Put the cleaned microphone in the stream mix.
    pub mic: bool,
    pub mic_volume: f32,
    /// Game, Chat, Media, Aux: on the stream or not.
    pub channels: [bool; 4],
    /// Game, Chat, Media, Aux: stream level, separate from what you hear.
    pub volumes: [f32; 4],
    /// Windows: the playback device the stream mix is played into. Pick the
    /// playback side of a cable and capture its recording side in OBS.
    /// Empty: the stream mix is not played anywhere.
    pub windows_device: String,
}

impl Default for StreamConfig {
    fn default() -> Self {
        Self {
            master: 1.0,
            mic: true,
            mic_volume: 1.0,
            // Your voice and the game. Chat is one switch away; music and
            // videos stay private unless you put them on.
            channels: [true, false, false, false],
            volumes: [1.0; 4],
            windows_device: String::new(),
        }
    }
}

fn deserialize_channels<'de, D>(deserializer: D) -> Result<[ChannelConfig; 4], D::Error>
where
    D: Deserializer<'de>,
{
    let parsed = Vec::<ChannelConfig>::deserialize(deserializer)?;
    let mut channels = std::array::from_fn(|_| ChannelConfig::default());
    for (slot, channel) in channels.iter_mut().zip(parsed.into_iter().take(4)) {
        *slot = channel;
    }
    Ok(channels)
}

impl Default for Config {
    fn default() -> Self {
        Self {
            version: CONFIG_VERSION,
            output_device: String::new(),
            input_device: String::new(),
            master_volume: 1.0,
            master_muted: false,
            balance: 0.0,
            route_unassigned_to_game: true,
            stream_mix: true,
            apply_balance_to_stream: false,
            start_on_login: false,
            theme_id: "default".to_string(),
            locale: String::new(),
            allow_volume_over_100: true,
            silence_apps: false,
            silence_chosen: false,
            windows_make_default: true,
            monitor_mic: false,
            sidetone_volume: 0.0,
            sidetone_source: SidetoneSource::Raw,
            ambient_threshold_db: default_ambient_threshold(),
            ambient_range_db: default_ambient_range(),
            saved_console: String::new(),
            saved_multimedia: String::new(),
            saved_comms_playback: String::new(),
            saved_comms_capture: String::new(),
            saved_capture: String::new(),
            output_chosen: false,
            setup_done: false,
            sink_chosen: false,
            known_games: Vec::new(),
            minimize_on_close: false,
            force_ignore_echo: false,
            windows_park_device: String::new(),
            windows_mic_cable: String::new(),
            windows_virtual_devices: false,
            windows_game_surround: true,
            channels: {
                let mut channels: [ChannelConfig; 4] =
                    std::array::from_fn(|_| ChannelConfig::default());
                // The leveler is a game feature. The other strips start with
                // it off; sanitize enforces that as well.
                for channel in channels.iter_mut().skip(1) {
                    channel.auto_level = false;
                }
                channels
            },
            pins: Vec::new(),
            mic: MicConfig::default(),
            headphones: HeadphoneParams::default(),
            stream: StreamConfig::default(),
        }
    }
}

impl Config {
    pub fn sanitize(&mut self) {
        self.version = CONFIG_VERSION;
        {
            let max_volume = if self.allow_volume_over_100 { 1.5 } else { 1.0 };
            let clean = |v: f32| if v.is_finite() { v.clamp(0.0, max_volume) } else { 1.0 };
            self.stream.master = clean(self.stream.master);
            self.stream.mic_volume = clean(self.stream.mic_volume);
            for volume in &mut self.stream.volumes {
                *volume = clean(*volume);
            }
            self.stream.windows_device = self.stream.windows_device.trim().to_string();
        }
        if self.theme_id.trim().is_empty() {
            self.theme_id = "default".to_string();
        }
        self.locale = self.locale.trim().to_string();
        let max_volume = if self.allow_volume_over_100 { 1.5 } else { 1.0 };
        self.master_volume = self.master_volume.clamp(0.0, max_volume);
        self.balance = self.balance.clamp(-1.0, 1.0);
        self.sidetone_volume = self.sidetone_volume.clamp(0.0, 1.0);
        self.ambient_threshold_db = self.ambient_threshold_db.clamp(-70.0, -10.0);
        self.ambient_range_db = self.ambient_range_db.clamp(-40.0, 0.0);
        for (index, channel) in self.channels.iter_mut().enumerate() {
            channel.volume = channel.volume.clamp(0.0, max_volume);
            channel.output_device = channel.output_device.trim().to_string();
            channel.eq.sanitize();
            // Auto-level is the Game strip's job. Background ducking only
            // makes sense on Media and Aux, where music and video live.
            channel.auto_level &= index == 0;
            channel.background_mode &= index >= 2;
        }
        self.windows_park_device = self.windows_park_device.trim().to_string();
        self.mic.volume = self.mic.volume.clamp(0.0, max_volume);
        self.mic.input_gain_db = self.mic.input_gain_db.clamp(0.0, 30.0);
        if self.mic.gate.is_legacy_mute() {
            self.mic.gate = GateParams::default();
        }
        if self.mic.compressor.is_legacy_harsh() {
            self.mic.compressor = CompressorParams::clean();
        }
        // The first build muted every program on startup. That also silenced
        // the capture, so the faders had nothing to change. Only a choice made
        // after that stays on.
        if self.silence_apps && !self.silence_chosen {
            self.silence_apps = false;
        }
        self.mic.gate.threshold_db = self.mic.gate.threshold_db.clamp(-80.0, 0.0);
        self.mic.gate.range_db = self.mic.gate.range_db.clamp(-40.0, 0.0);
        self.mic.gate.attack_ms = self.mic.gate.attack_ms.clamp(0.0, 200.0);
        self.mic.gate.hold_ms = self.mic.gate.hold_ms.clamp(0.0, 1_000.0);
        self.mic.gate.release_ms = self.mic.gate.release_ms.clamp(0.0, 2_000.0);
        self.mic.gate.hysteresis_db = self.mic.gate.hysteresis_db.clamp(1.0, 24.0);
        self.mic.voice.strength = self.mic.voice.strength.clamp(0.0, 1.0);
        self.mic.voice.pitch_semitones = self.mic.voice.pitch_semitones.clamp(-12.0, 12.0);
        self.mic.voice.formant_semitones = self.mic.voice.formant_semitones.clamp(-12.0, 12.0);
        self.mic.voice.pitch_mix = self.mic.voice.pitch_mix.clamp(0.0, 1.0);
        self.mic.voice.target_threshold = self.mic.voice.target_threshold.clamp(0.2, 0.8);
        let had_profile = !self.mic.voice_profile.is_empty();
        self.mic.voice_profile.retain(|value| value.is_finite());
        // 256 numbers of voiceprint, optionally followed by your level and
        // tilt and three seconds of voice for Voice Lock (see
        // VOICE_PROFILE_LEN). Profiles from the first Voice Lock (256 +
        // 48,000) came from a different chain: keep only their voiceprint.
        if self.mic.voice_profile.len() == 256 + 48_000 {
            self.mic.voice_profile.truncate(256);
        }
        let len = self.mic.voice_profile.len();
        if len != 256 && len != boombox_dsp::VOICE_PROFILE_LEN {
            // Keep the saved data instead of deleting it. The UI marks it as
            // needing repair, and enrollment can replace it later.
            self.mic.voice_profile_invalid = had_profile;
        } else {
            let norm = self
                .mic
                .voice_profile[..256]
                .iter()
                .map(|value| value * value)
                .sum::<f32>()
                .sqrt();
            if norm > 1.0e-6 {
                for value in &mut self.mic.voice_profile[..256] {
                    *value /= norm;
                }
                self.mic.voice_profile_invalid = false;
            } else {
                self.mic.voice_profile_invalid = had_profile;
            }
        }
        self.mic.compressor.threshold_db = self.mic.compressor.threshold_db.clamp(-60.0, 0.0);
        self.mic.compressor.ratio = self.mic.compressor.ratio.clamp(1.0, 20.0);
        self.mic.compressor.attack_ms = self.mic.compressor.attack_ms.clamp(0.0, 200.0);
        self.mic.compressor.release_ms = self.mic.compressor.release_ms.clamp(0.0, 1_000.0);
        self.mic.compressor.makeup_db = self.mic.compressor.makeup_db.clamp(0.0, 24.0);
        self.mic.eq.sanitize();
        for pin in &mut self.pins {
            pin.match_key = pin.match_key.trim().to_ascii_lowercase();
        }
        self.pins.retain(|pin| !pin.match_key.is_empty());
        for key in &mut self.known_games {
            *key = key.trim().to_ascii_lowercase();
        }
        self.known_games.retain(|key| !key.is_empty());
        self.known_games.sort();
        self.known_games.dedup();
    }

    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        let parse_error = |source| ConfigError::Parse {
            path: path.to_path_buf(),
            source,
        };
        let value: serde_json::Value = serde_json::from_str(&text).map_err(parse_error)?;
        // Before version 7 there were five mic modes. They load as the two
        // that remain; "light" was Microphone with noise reduction on.
        let old_mode = value
            .pointer("/mic/voice/mode")
            .and_then(|mode| mode.as_str())
            .map(str::to_owned);
        let mut cfg: Config = serde_json::from_value(value).map_err(parse_error)?;
        if cfg.version < 7 {
            // Version 1 files stored Light as the default, which meant "off".
            cfg.mic.voice.denoise = cfg.version >= 2 && old_mode.as_deref() == Some("light");
        }
        if cfg.version < 3 {
            cfg.mic.eq = EqSettings::flat();
            cfg.mic.voice.pitch_mix = 1.0;
        }
        if cfg.version < 4 {
            cfg.allow_volume_over_100 = cfg.master_volume > 1.0
                || cfg.mic.volume > 1.0
                || cfg.channels.iter().any(|c| c.volume > 1.0);
        }
        if cfg.version < 6 {
            // Older target profiles were too strict. Relax them unless the
            // person had deliberately chosen a looser threshold.
            cfg.mic.voice.target_threshold = cfg.mic.voice.target_threshold.min(0.42);
            cfg.mic.voice.strength = cfg.mic.voice.strength.min(0.8);
        }
        cfg.sanitize();
        Ok(cfg)
    }

    /// Called when the settings file could not be read: copies it aside as
    /// `config.unreadable-<seconds>.json` before the app runs on defaults, so
    /// the next save cannot destroy the person's settings. Returns the copy.
    pub fn keep_unreadable(path: &Path) -> Option<PathBuf> {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let copy = path.with_file_name(format!("config.unreadable-{stamp}.json"));
        fs::copy(path, &copy).ok().map(|_| copy)
    }

    /// Missing file means "use the defaults". A file that exists but is not
    /// valid JSON is an error, so we never overwrite a broken file on the
    /// next save without the person seeing the problem.
    pub fn load_or_default(path: &Path) -> Result<Self, ConfigError> {
        if !path.exists() {
            return Ok(Config::default());
        }
        Self::load(path)
    }

    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(|source| ConfigError::Write {
                path: path.to_path_buf(),
                source,
            })?;
        }
        let text = serde_json::to_string_pretty(self).map_err(|source| ConfigError::Parse {
            path: path.to_path_buf(),
            source,
        })?;
        let tmp = temp_path_for(path);
        fs::write(&tmp, text + "\n").map_err(|source| ConfigError::Write {
            path: tmp.clone(),
            source,
        })?;
        replace_file(&tmp, path).map_err(|source| ConfigError::Write {
            path: path.to_path_buf(),
            source,
        })?;
        Ok(())
    }

    pub fn upsert_pin(&mut self, match_key: &str, label: &str, target: RouteTarget) {
        let key = match_key.trim().to_ascii_lowercase();
        if key.is_empty() {
            return;
        }
        if let Some(pin) = self.pins.iter_mut().find(|pin| pin.match_key == key) {
            pin.label = label.to_string();
            pin.target = target;
        } else {
            self.pins.push(Pin {
                match_key: key,
                label: label.to_string(),
                target,
                leave_device: target == RouteTarget::Chat,
                mic_cleaner: "app".to_string(),
            });
        }
    }

    pub fn mic_cleaner_for(&self, match_key: &str) -> &str {
        self.pin_for(match_key)
            .map(|pin| pin.mic_cleaner.as_str())
            .filter(|value| *value == "boombox" || *value == "app")
            .unwrap_or("app")
    }

    pub fn set_mic_cleaner(&mut self, match_key: &str, label: &str, cleaner: &str) {
        let cleaner = if cleaner == "boombox" { "boombox" } else { "app" };
        let key = match_key.trim().to_ascii_lowercase();
        if key.is_empty() {
            return;
        }
        if let Some(pin) = self.pins.iter_mut().find(|pin| pin.match_key == key) {
            pin.mic_cleaner = cleaner.to_string();
        } else {
            self.pins.push(Pin {
                match_key: key,
                label: label.to_string(),
                target: RouteTarget::Chat,
                leave_device: true,
                mic_cleaner: cleaner.to_string(),
            });
        }
    }

    pub fn set_leave_device(&mut self, match_key: &str, label: &str, leave: bool) {
        let key = match_key.trim().to_ascii_lowercase();
        if key.is_empty() {
            return;
        }
        if let Some(pin) = self.pins.iter_mut().find(|pin| pin.match_key == key) {
            pin.leave_device = leave;
            if pin.label.is_empty() {
                pin.label = label.to_string();
            }
        } else {
            self.pins.push(Pin {
                match_key: key,
                label: label.to_string(),
                target: RouteTarget::Chat,
                leave_device: leave,
                mic_cleaner: "app".to_string(),
            });
        }
    }

    pub fn forget_pin(&mut self, match_key: &str) {
        let key = match_key.trim().to_ascii_lowercase();
        self.pins.retain(|pin| pin.match_key != key);
    }

    pub fn pin_for(&self, match_key: &str) -> Option<&Pin> {
        let key = match_key.trim().to_ascii_lowercase();
        self.pins.iter().find(|pin| pin.match_key == key)
    }

    /// Merge freshly detected game keys into the remembered list. Returns
    /// true when the list changed, so the caller knows to save.
    pub fn remember_games(&mut self, games: impl IntoIterator<Item = String>) -> bool {
        let mut merged = self.known_games.clone();
        merged.extend(games.into_iter().map(|key| key.trim().to_ascii_lowercase()));
        merged.retain(|key| !key.is_empty());
        merged.sort();
        merged.dedup();
        let changed = merged != self.known_games;
        self.known_games = merged;
        changed
    }
}

fn temp_path_for(path: &Path) -> PathBuf {
    let mut tmp = path.to_path_buf();
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config.json");
    tmp.set_file_name(format!(".{name}.tmp"));
    tmp
}

fn replace_file(tmp: &Path, path: &Path) -> std::io::Result<()> {
    match fs::rename(tmp, path) {
        Ok(()) => Ok(()),
        Err(err) => {
            // On Windows, rename will not replace a file that is already there.
            if path.exists() {
                fs::remove_file(path)?;
                fs::rename(tmp, path)
            } else {
                Err(err)
            }
        }
    }
}

pub fn detect_installed_games() -> Vec<String> {
    #[cfg(windows)]
    {
        windows_detect_installed_games()
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

#[cfg(windows)]
fn windows_detect_installed_games() -> Vec<String> {
    let mut games = std::collections::BTreeSet::new();
    for root in steam_library_roots() {
        scan_steam_common(&root.join("steamapps").join("common"), &mut games);
    }
    for root in epic_manifest_roots() {
        scan_dir_for_exes(&root, 3, &mut games);
    }
    for root in gog_roots() {
        scan_dir_for_exes(&root, 2, &mut games);
    }
    for root in ubisoft_roots() {
        scan_dir_for_exes(&root, 2, &mut games);
    }
    for root in xbox_roots() {
        scan_dir_for_exes(&root, 2, &mut games);
    }
    games.into_iter().collect()
}

#[cfg(windows)]
fn steam_library_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for key in [r"SOFTWARE\WOW6432Node\Valve\Steam", r"SOFTWARE\Valve\Steam"] {
        if let Some(path) = reg_read_string(
            windows::Win32::System::Registry::HKEY_LOCAL_MACHINE,
            key,
            "InstallPath",
        )
        .or_else(|| {
            reg_read_string(
                windows::Win32::System::Registry::HKEY_CURRENT_USER,
                key,
                "SteamPath",
            )
        }) {
            roots.push(PathBuf::from(path));
        }
    }
    let mut parsed = Vec::new();
    for root in &roots {
        let vdf = root.join("steamapps").join("libraryfolders.vdf");
        if let Ok(text) = fs::read_to_string(&vdf) {
            for line in text.lines() {
                let line = line.trim();
                if let Some(idx) = line.find("\"path\"") {
                    let rest = &line[idx + 6..];
                    if let Some(first) = rest.find('"') {
                        let rest = &rest[first + 1..];
                        if let Some(end) = rest.find('"') {
                            let raw = rest[..end].replace("\\\\", "\\");
                            if !raw.is_empty() {
                                parsed.push(PathBuf::from(raw));
                            }
                        }
                    }
                }
            }
        }
    }
    roots.extend(parsed);
    roots.sort();
    roots.dedup();
    roots
}

#[cfg(windows)]
fn epic_manifest_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(pd) = std::env::var_os("ProgramData") {
        roots.push(
            PathBuf::from(pd)
                .join("Epic")
                .join("EpicGamesLauncher")
                .join("Data")
                .join("Manifests"),
        );
    }
    roots
}

#[cfg(windows)]
fn gog_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for key in [
        r"SOFTWARE\WOW6432Node\GOG.com\Games",
        r"SOFTWARE\GOG.com\Games",
    ] {
        roots.extend(reg_subkey_values(
            windows::Win32::System::Registry::HKEY_LOCAL_MACHINE,
            key,
            "path",
        ));
    }
    if let Some(pf86) = std::env::var_os("ProgramFiles(x86)") {
        roots.push(PathBuf::from(pf86).join("GOG Galaxy").join("Games"));
    }
    if let Some(pf) = std::env::var_os("ProgramFiles") {
        roots.push(PathBuf::from(pf).join("GOG Galaxy").join("Games"));
    }
    roots
}

#[cfg(windows)]
fn ubisoft_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(pf86) = std::env::var_os("ProgramFiles(x86)") {
        roots.push(
            PathBuf::from(pf86)
                .join("Ubisoft")
                .join("Ubisoft Game Launcher")
                .join("games"),
        );
    }
    if let Some(pf) = std::env::var_os("ProgramFiles") {
        roots.push(
            PathBuf::from(pf)
                .join("Ubisoft")
                .join("Ubisoft Game Launcher")
                .join("games"),
        );
    }
    roots
}

#[cfg(windows)]
fn xbox_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for drive in ["C:\\", "D:\\", "E:\\", "F:\\"] {
        let p = PathBuf::from(drive).join("XboxGames");
        if p.exists() {
            roots.push(p);
        }
        let p = PathBuf::from(drive).join("ModifiableWindowsApps");
        if p.exists() {
            roots.push(p);
        }
    }
    roots
}

#[cfg(windows)]
fn scan_steam_common(common: &Path, games: &mut std::collections::BTreeSet<String>) {
    let Ok(entries) = fs::read_dir(common) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            scan_dir_for_exes(&path, 2, games);
        }
    }
}

#[cfg(windows)]
fn scan_dir_for_exes(dir: &Path, depth: usize, games: &mut std::collections::BTreeSet<String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if depth > 0 {
                let name = path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if matches!(
                    name.as_str(),
                    "redist"
                        | "redistributable"
                        | "directx"
                        | "dotnet"
                        | "vc"
                        | "support"
                        | "tools"
                        | "engine"
                        | "crashreporter"
                        | "easyanticheat"
                        | "battleye"
                        | "installer"
                ) {
                    continue;
                }
                scan_dir_for_exes(&path, depth - 1, games);
            }
            continue;
        }
        let Some(ext) = path.extension().and_then(|s| s.to_str()) else {
            continue;
        };
        if !ext.eq_ignore_ascii_case("exe") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let key = normalize_game_key(stem);
        if key.is_empty() || is_launcher_or_utility(&key) {
            continue;
        }
        games.insert(key);
    }
}

#[cfg(windows)]
fn normalize_game_key(stem: &str) -> String {
    let mut key = stem.trim().to_ascii_lowercase();
    for suffix in [
        "-win64-shipping",
        "-win64",
        "-win32-shipping",
        "-win32",
        "_shipping",
        "_win64",
        "_x64",
    ] {
        if key.ends_with(suffix) {
            key.truncate(key.len() - suffix.len());
            break;
        }
    }
    key.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
        .to_string()
}

#[cfg(windows)]
fn is_launcher_or_utility(key: &str) -> bool {
    matches!(
        key,
        "launcher"
            | "gamelauncher"
            | "unitycrashhandler64"
            | "unitycrashhandler32"
            | "crashreportclient"
            | "ue4prereqsetup_x64"
            | "dxsetup"
            | "vc_redist.x64"
            | "vc_redist.x86"
            | "unins000"
            | "uninstall"
            | "setup"
            | "installer"
            | "updater"
            | "patcher"
            | "easyanticheat_setup"
            | "battleye_launcher"
            | "cefprocess"
            | "crashpad_handler"
            | "webhelper"
    )
}

#[cfg(windows)]
fn reg_read_string(
    root: windows::Win32::System::Registry::HKEY,
    subkey: &str,
    value: &str,
) -> Option<String> {
    use windows::core::PCWSTR;
    use windows::Win32::System::Registry::{
        RegOpenKeyExW, RegQueryValueExW, HKEY, KEY_READ, REG_VALUE_TYPE,
    };
    unsafe {
        let wide: Vec<u16> = subkey.encode_utf16().chain(std::iter::once(0)).collect();
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(root, PCWSTR(wide.as_ptr()), Some(0), KEY_READ, &mut hkey).is_err() {
            return None;
        }
        let vwide: Vec<u16> = value.encode_utf16().chain(std::iter::once(0)).collect();
        let mut len: u32 = 0;
        let mut kind = REG_VALUE_TYPE::default();
        if RegQueryValueExW(
            hkey,
            PCWSTR(vwide.as_ptr()),
            None,
            Some(&mut kind),
            None,
            Some(&mut len),
        )
        .is_err()
            || len == 0
        {
            let _ = windows::Win32::System::Registry::RegCloseKey(hkey);
            return None;
        }
        let mut buf = vec![0u8; len as usize];
        if RegQueryValueExW(
            hkey,
            PCWSTR(vwide.as_ptr()),
            None,
            Some(&mut kind),
            Some(buf.as_mut_ptr()),
            Some(&mut len),
        )
        .is_err()
        {
            let _ = windows::Win32::System::Registry::RegCloseKey(hkey);
            return None;
        }
        let _ = windows::Win32::System::Registry::RegCloseKey(hkey);
        let u16s: Vec<u16> = buf
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        let end = u16s.iter().position(|c| *c == 0).unwrap_or(u16s.len());
        let s = String::from_utf16_lossy(&u16s[..end]).trim().to_string();
        if s.is_empty() {
            None
        } else {
            Some(s)
        }
    }
}

#[cfg(windows)]
fn reg_subkey_values(
    root: windows::Win32::System::Registry::HKEY,
    subkey: &str,
    value: &str,
) -> Vec<PathBuf> {
    use windows::core::PCWSTR;
    use windows::Win32::System::Registry::{RegEnumKeyExW, RegOpenKeyExW, HKEY, KEY_READ};
    let mut out = Vec::new();
    unsafe {
        let wide: Vec<u16> = subkey.encode_utf16().chain(std::iter::once(0)).collect();
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(root, PCWSTR(wide.as_ptr()), Some(0), KEY_READ, &mut hkey).is_err() {
            return out;
        }
        let mut index = 0u32;
        loop {
            let mut name = [0u16; 256];
            let mut len = name.len() as u32;
            if RegEnumKeyExW(
                hkey,
                index,
                Some(windows::core::PWSTR(name.as_mut_ptr())),
                &mut len,
                None,
                Some(windows::core::PWSTR::null()),
                None,
                None,
            )
            .is_err()
            {
                break;
            }
            let child = String::from_utf16_lossy(&name[..len as usize]);
            let child_path = format!("{}\\{}", subkey, child);
            if let Some(path) = reg_read_string(root, &child_path, value) {
                out.push(PathBuf::from(path));
            }
            index += 1;
        }
        let _ = windows::Win32::System::Registry::RegCloseKey(hkey);
    }
    out
}

pub fn config_dir() -> PathBuf {
    if let Some(dir) = env_path("XDG_CONFIG_HOME") {
        return dir.join("boombox");
    }
    if cfg!(windows) {
        if let Some(dir) = env_path("APPDATA") {
            return dir.join("Boom-Box");
        }
    }
    home_dir().join(".config").join("boombox")
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.json")
}

/// The settings file from before the Boom-Box rename (`%APPDATA%\Keel` on Windows).
pub fn legacy_config_path() -> PathBuf {
    if let Some(dir) = env_path("XDG_CONFIG_HOME") {
        return dir.join("keel").join("config.json");
    }
    if cfg!(windows) {
        if let Some(dir) = env_path("APPDATA") {
            return dir.join("Keel").join("config.json");
        }
    }
    home_dir().join(".config").join("keel").join("config.json")
}

/// Copies an old settings file to `new` when `new` does not exist yet. The old
/// file is kept. Returns true when a copy was made.
pub fn copy_legacy_config(old: &std::path::Path, new: &std::path::Path) -> std::io::Result<bool> {
    if new.exists() || !old.is_file() {
        return Ok(false);
    }
    if let Some(parent) = new.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::copy(old, new)?;
    Ok(true)
}

/// Brings the pre-rename settings over to the Boom-Box location on first run.
pub fn migrate_legacy_config() -> std::io::Result<bool> {
    copy_legacy_config(&legacy_config_path(), &config_path())
}
pub fn state_dir() -> PathBuf {
    if let Some(dir) = env_path("XDG_STATE_HOME") {
        return dir.join("boombox");
    }
    if cfg!(windows) {
        if let Some(dir) = env_path("APPDATA") {
            return dir.join("Boom-Box");
        }
    }
    home_dir().join(".local").join("state").join("boombox")
}

/// Where `boombox.log` is appended.
///
/// On Windows this is `%LOCALAPPDATA%\BoomBox\logs`, which stays on this PC
/// (it is not the roaming profile). Settings stay in `%APPDATA%\BoomBox`.
pub fn log_dir() -> PathBuf {
    resolve_log_dir(
        cfg!(windows),
        env_path("LOCALAPPDATA").as_deref(),
        env_path("APPDATA").as_deref(),
        env_path("XDG_STATE_HOME").as_deref(),
        &home_dir(),
    )
}

fn resolve_log_dir(
    windows: bool,
    local_app_data: Option<&Path>,
    app_data: Option<&Path>,
    xdg_state: Option<&Path>,
    home: &Path,
) -> PathBuf {
    if windows {
        if let Some(dir) = local_app_data {
            return dir.join("Boom-Box").join("logs");
        }
        if let Some(dir) = app_data {
            return dir.join("Boom-Box").join("logs");
        }
        return home.join("AppData").join("Local").join("Boom-Box").join("logs");
    }
    if let Some(dir) = xdg_state {
        return dir.join("boombox");
    }
    home.join(".local").join("state").join("boombox")
}

fn env_path(key: &str) -> Option<PathBuf> {
    let value = std::env::var(key).ok()?;
    if value.is_empty() {
        None
    } else {
        Some(PathBuf::from(value))
    }
}

fn home_dir() -> PathBuf {
    if let Some(dir) = env_path("HOME") {
        return dir;
    }
    if let Some(dir) = env_path("USERPROFILE") {
        return dir;
    }
    PathBuf::from(".")
}

/// Stops a second copy of BoomBox from loading the same virtual devices.
#[cfg(not(windows))]
pub struct InstanceLock {
    path: PathBuf,
}

#[cfg(windows)]
pub struct InstanceLock {
    mutex: usize,
}

impl InstanceLock {
    pub fn acquire() -> Result<Self, String> {
        #[cfg(windows)]
        {
            #[link(name = "kernel32")]
            extern "system" {
                fn CreateMutexW(
                    attributes: *mut core::ffi::c_void,
                    initial_owner: i32,
                    name: *const u16,
                ) -> *mut core::ffi::c_void;
                fn GetLastError() -> u32;
                fn CloseHandle(handle: *mut core::ffi::c_void) -> i32;
            }
            const ERROR_ALREADY_EXISTS: u32 = 183;
            let name: Vec<u16> = "Local\\Boom-Box.SingleInstance.v1\0".encode_utf16().collect();
            let handle = unsafe { CreateMutexW(std::ptr::null_mut(), 0, name.as_ptr()) };
            if handle.is_null() {
                return Err(format!(
                    "could not create the Boom-Box single-instance lock ({:#x})",
                    unsafe { GetLastError() }
                ));
            }
            if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
                unsafe { CloseHandle(handle) };
                return Err("Boom-Box is already running.".into());
            }
            Ok(Self {
                mutex: handle as usize,
            })
        }
        #[cfg(not(windows))]
        {
            let dir = state_dir();
            fs::create_dir_all(&dir)
                .map_err(|err| format!("could not create {}: {err}", dir.display()))?;
            let path = dir.join("boombox.pid");
            if let Ok(text) = fs::read_to_string(&path) {
                if let Ok(pid) = text.trim().parse::<u32>() {
                    if pid != std::process::id() && pid_alive(pid) {
                        return Err(format!("Boom-Box is already running (process {pid})."));
                    }
                }
            }
            fs::write(&path, std::process::id().to_string())
                .map_err(|err| format!("could not write {}: {err}", path.display()))?;
            Ok(Self { path })
        }
    }
}

#[cfg(not(windows))]
impl Drop for InstanceLock {
    fn drop(&mut self) {
        if let Ok(text) = fs::read_to_string(&self.path) {
            if text.trim() == std::process::id().to_string() {
                let _ = fs::remove_file(&self.path);
            }
        }
    }
}

#[cfg(windows)]
impl Drop for InstanceLock {
    fn drop(&mut self) {
        #[link(name = "kernel32")]
        extern "system" {
            fn CloseHandle(handle: *mut core::ffi::c_void) -> i32;
        }
        unsafe {
            CloseHandle(self.mutex as *mut core::ffi::c_void);
        }
    }
}

#[cfg(not(windows))]
fn pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        Path::new(&format!("/proc/{pid}")).exists()
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

/// Named equalizer starting points. Bands are stored in full, so renaming or
/// removing a preset later does not change a file the user has already saved;
/// such a file just shows as Custom. `key` names the label (`preset.<key>`)
/// and its description (`preset.<key>.hint`) in the string catalogs.
pub struct EqPreset {
    pub key: &'static str,
    pub eq: EqSettings,
}

/// Eight presets that each sound different. There used to be fourteen, and
/// several were near-copies of each other (three bass lifts, three treble
/// lifts).
pub fn eq_presets() -> [EqPreset; 8] {
    [
        EqPreset {
            key: "flat",
            eq: EqSettings::flat(),
        },
        EqPreset {
            key: "bass_boost",
            eq: with_gains(|bands| {
                bands[0].gain_db = 6.0;
                bands[0].frequency_hz = 100.0;
                bands[1].gain_db = 2.0;
                bands[1].frequency_hz = 160.0;
            }),
        },
        EqPreset {
            key: "bass_cut",
            eq: with_gains(|bands| {
                bands[0].gain_db = -5.0;
                bands[0].frequency_hz = 110.0;
                bands[1].gain_db = -1.5;
            }),
        },
        EqPreset {
            key: "voice",
            eq: with_gains(|bands| {
                bands[0].gain_db = -2.0;
                bands[5].gain_db = 2.5;
                bands[5].frequency_hz = 2_500.0;
                bands[5].q = 1.1;
                bands[9].enabled = true;
                bands[9].frequency_hz = 100.0;
            }),
        },
        EqPreset {
            key: "footsteps",
            eq: with_gains(|bands| {
                // Less low rumble and boxy mids, more of the 2-5 kHz detail
                // where steps, reloads and voices cut through.
                bands[0].gain_db = -3.0;
                bands[0].frequency_hz = 100.0;
                bands[2].gain_db = -2.0;
                bands[2].frequency_hz = 350.0;
                bands[6].gain_db = 4.0;
                bands[6].frequency_hz = 3_500.0;
                bands[6].q = 1.0;
            }),
        },
        EqPreset {
            key: "warm",
            eq: with_gains(|bands| {
                bands[0].gain_db = 3.0;
                bands[0].frequency_hz = 120.0;
                bands[5].gain_db = -2.0;
                bands[8].gain_db = -1.5;
            }),
        },
        EqPreset {
            key: "bright",
            eq: with_gains(|bands| {
                bands[0].gain_db = -2.0;
                bands[5].gain_db = 2.0;
                bands[8].gain_db = 3.0;
                bands[8].frequency_hz = 10_000.0;
            }),
        },
        EqPreset {
            key: "late_night",
            eq: with_gains(|bands| {
                bands[0].gain_db = -2.5;
                bands[4].gain_db = -2.0;
                bands[8].gain_db = -3.0;
                bands[9].enabled = true;
                bands[9].frequency_hz = 60.0;
            }),
        },
    ]
}

fn with_gains(edit: impl FnOnce(&mut [EqBand; MAX_BANDS])) -> EqSettings {
    let mut eq = EqSettings::flat();
    edit(&mut eq.bands);
    eq
}

/// The key of the preset these settings are exactly, if any.
pub fn matching_preset_key(eq: &EqSettings) -> Option<&'static str> {
    if !eq.enabled {
        return None;
    }
    eq_presets().into_iter().find_map(|preset| {
        if preset_eq_matches(&preset.eq, eq) {
            Some(preset.key)
        } else {
            None
        }
    })
}

fn preset_eq_matches(a: &EqSettings, b: &EqSettings) -> bool {
    if a.enabled != b.enabled {
        return false;
    }
    a.bands.iter().zip(b.bands.iter()).all(|(left, right)| {
        left.kind == right.kind
            && left.enabled == right.enabled
            && (left.frequency_hz - right.frequency_hz).abs() < 0.5
            && (left.gain_db - right.gain_db).abs() < 0.05
            && (left.q - right.q).abs() < 0.02
    })
}

/// "firefox" from "firefox", or from a path. Empty binary falls back to the label.
pub fn match_key_for(binary: &str, label: &str) -> String {
    let binary = binary.trim();
    let file = if binary.is_empty() {
        label.trim()
    } else {
        binary.rsplit(['/', '\\']).next().unwrap_or(binary).trim()
    };
    file.to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn close_button_quits_by_default() {
        assert!(!Config::default().minimize_on_close);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        fs::write(&path, r#"{ "version": 5 }"#).unwrap();
        assert!(!Config::load(&path).unwrap().minimize_on_close);
    }

    #[test]
    fn default_config_round_trips_through_json() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut original = Config::default();
        original.balance = -0.25;
        original.master_muted = true;
        original.upsert_pin("firefox", "Firefox", RouteTarget::Media);
        original.channels[1].volume = 0.4;
        original.channels[1].eq.bands[3].gain_db = 2.5;
        original.save(&path).unwrap();

        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded.balance, original.balance);
        assert!(loaded.master_muted);
        assert_eq!(loaded.pins, original.pins);
        assert_eq!(loaded.channels[1].volume, 0.4);
        assert!((loaded.channels[1].eq.bands[3].gain_db - 2.5).abs() < 0.001);
        assert!(!path.with_extension("json.tmp").exists());
        assert!(
            !dir.path().join(".config.json.tmp").exists(),
            "temporary save file was left behind"
        );
    }

    #[test]
    fn missing_file_is_the_default_and_garbage_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("nope.json");
        let loaded = Config::load_or_default(&missing).unwrap();
        assert_eq!(loaded, Config::default());

        let broken = dir.path().join("broken.json");
        fs::write(&broken, "{ this is not json").unwrap();
        assert!(Config::load_or_default(&broken).is_err());
        let copy = Config::keep_unreadable(&broken).expect("a copy");
        assert_eq!(fs::read_to_string(copy).unwrap(), "{ this is not json");
    }

    #[test]
    fn the_a50x_profile_name_loads_both_ways_and_saves_one_way() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        for name in ["astro_a50x", "astro_a50_x"] {
            fs::write(&path, format!(r#"{{ "headphones": {{ "profile": "{name}" }} }}"#)).unwrap();
            let loaded = Config::load(&path).unwrap();
            assert_eq!(loaded.headphones.profile, boombox_dsp::HeadsetProfile::AstroA50X);
            loaded.save(&path).unwrap();
            assert!(fs::read_to_string(&path).unwrap().contains("\"astro_a50x\""));
        }
    }

    #[test]
    fn out_of_range_values_are_clamped_on_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        fs::write(
            &path,
            r#"{
                "version": 4,
                "allow_volume_over_100": true,
                "master_volume": 9,
                "balance": 4,
                "sidetone_volume": 4,
                "channels": [
                    { "volume": -2, "muted": false, "eq": { "enabled": true, "bands": [
                        { "kind": "peak", "frequency_hz": 999999, "gain_db": 40, "q": 0.01, "enabled": true }
                    ] } }
                ],
                "pins": [ { "match_key": "  Game.EXE ", "label": "Game", "target": "chat" } ]
            }"#,
        )
        .unwrap();
        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded.master_volume, 1.5);
        assert_eq!(loaded.balance, 1.0);
        assert_eq!(loaded.sidetone_volume, 1.0);
        assert_eq!(loaded.channels[0].volume, 0.0);
        let band = loaded.channels[0].eq.bands[0];
        assert_eq!(band.frequency_hz, 20_000.0);
        assert_eq!(band.gain_db, 18.0);
        assert_eq!(band.q, 0.2);
        assert_eq!(loaded.pins[0].match_key, "game.exe");
        assert_eq!(loaded.pins[0].target, RouteTarget::Chat);
        // Bands that were not in the file come back as the normal flat set.
        assert_eq!(loaded.channels[0].eq.bands.len(), MAX_BANDS);
    }

    #[test]
    fn over_100_is_clamped_when_not_allowed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        fs::write(
            &path,
            r#"{
                "version": 4,
                "allow_volume_over_100": false,
                "master_volume": 1.4,
                "channels": [
                    { "volume": 1.3, "muted": false, "eq": { "enabled": true, "bands": [] } },
                    { "volume": 0.5, "muted": false, "eq": { "enabled": true, "bands": [] } },
                    { "volume": 0.5, "muted": false, "eq": { "enabled": true, "bands": [] } },
                    { "volume": 0.5, "muted": false, "eq": { "enabled": true, "bands": [] } }
                ],
                "pins": [],
                "mic": { "volume": 1.2, "muted": false, "gate": {"enabled": false, "threshold_db": -45.0, "range_db": -25.0, "attack_ms": 2.0, "hold_ms": 60.0, "release_ms": 120.0, "hysteresis_db": 4.0}, "voice": {"mode": "off", "strength": 0.65}, "voice_profile": [], "compressor": {"enabled": true, "threshold_db": -18.0, "ratio": 3.0, "attack_ms": 5.0, "release_ms": 120.0, "makeup_db": 0.0}, "eq": {"enabled": true, "bands": [] } }
            }"#,
        )
        .unwrap();
        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded.master_volume, 1.0);
        assert_eq!(loaded.channels[0].volume, 1.0);
        assert_eq!(loaded.mic.volume, 1.0);
    }

    #[test]
    fn voice_settings_are_lightweight_by_default_and_sanitized() {
        let mut config = Config::default();
        assert_eq!(config.mic.voice.mode, boombox_dsp::VoiceMode::Microphone);
        assert!(!config.mic.voice.denoise);
        assert_eq!(config.mic.voice.pitch_semitones, 0.0);
        assert_eq!(config.mic.voice.formant_semitones, 0.0);
        assert_eq!(config.mic.voice.pitch_mix, 1.0);
        assert_eq!(config.mic.mic_type, boombox_dsp::MicType::Unknown);
        config.mic.voice.pitch_semitones = 40.0;
        config.mic.voice.formant_semitones = -40.0;
        config.mic.voice.pitch_mix = 4.0;
        config.mic.voice.target_threshold = 9.0;
        config.mic.voice_profile = vec![3.0, 4.0];
        config.sanitize();
        assert_eq!(config.mic.voice.pitch_semitones, 12.0);
        assert_eq!(config.mic.voice.formant_semitones, -12.0);
        assert_eq!(config.mic.voice.pitch_mix, 1.0);
        assert_eq!(config.mic.voice.target_threshold, 0.8);
        assert_eq!(config.mic.voice_profile, vec![3.0, 4.0]);
        assert!(config.mic.voice_profile_invalid);
    }

    #[test]
    fn pins_update_and_forget_by_key() {
        let mut cfg = Config::default();
        cfg.upsert_pin("Talk", "Talk", RouteTarget::Chat);
        cfg.upsert_pin("talk", "Talk Nightly", RouteTarget::Aux);
        assert_eq!(cfg.pins.len(), 1);
        assert_eq!(cfg.pins[0].target, RouteTarget::Aux);
        assert_eq!(cfg.pins[0].label, "Talk Nightly");
        cfg.forget_pin("TALK");
        assert!(cfg.pins.is_empty());
    }

    #[test]
    fn partial_file_keeps_defaults_for_missing_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        fs::write(&path, r#"{ "balance": -1 }"#).unwrap();
        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded.balance, -1.0);
        assert_eq!(loaded.master_volume, Config::default().master_volume);
        assert!(loaded.stream_mix);
        assert_eq!(loaded.channels.len(), 4);
        // A file written before the leveler existed starts with it on Game.
        assert!(loaded.channels[0].auto_level);
        assert!(!loaded.channels[1].auto_level);
        assert!(!loaded.channels[2].background_mode);
    }

    #[test]
    fn auto_level_is_game_only_and_background_mode_is_media_aux_only() {
        let mut config = Config::default();
        assert!(config.channels[0].auto_level);
        assert!(!config.channels[1].auto_level);
        assert!(!config.channels[2].auto_level);
        assert!(!config.channels[3].auto_level);

        config.channels[1].auto_level = true;
        config.channels[3].auto_level = true;
        config.channels[0].background_mode = true;
        config.channels[2].background_mode = true;
        config.sanitize();

        assert!(config.channels[0].auto_level);
        assert!(!config.channels[1].auto_level);
        assert!(!config.channels[3].auto_level);
        assert!(!config.channels[0].background_mode);
        assert!(config.channels[2].background_mode);
    }

    #[test]
    fn presets_round_trip_their_keys() {
        let presets = eq_presets();
        for (index, preset) in presets.iter().enumerate() {
            assert_eq!(matching_preset_key(&preset.eq), Some(preset.key));
            assert!(!presets[..index]
                .iter()
                .any(|earlier| earlier.key == preset.key));
        }
        let mut custom = EqSettings::flat();
        custom.bands[3].gain_db = 1.25;
        assert_eq!(matching_preset_key(&custom), None);
    }

    fn preset(key: &str) -> EqSettings {
        eq_presets().into_iter().find(|preset| preset.key == key).unwrap().eq
    }

    #[test]
    fn presets_do_what_their_names_say() {
        let db = |key: &str, hz: f32| boombox_dsp::response_db(&preset(key), hz, 48_000.0);
        assert!(db("bass_boost", 80.0) > 4.0);
        assert!(db("bass_cut", 80.0) < -3.0);
        assert!(db("footsteps", 3_500.0) > 3.0 && db("footsteps", 50.0) < -2.0);
        assert!(db("voice", 2_500.0) > 2.0 && db("voice", 50.0) < -2.0);
        assert!(db("bright", 16_000.0) > 2.0 && db("bright", 50.0) < -1.0);
        assert!(db("warm", 50.0) > 2.0 && db("warm", 2_500.0) < -1.0);
        assert!(db("late_night", 50.0) < -2.0 && db("late_night", 16_000.0) < -2.0);
    }

    /// Every two presets differ audibly somewhere: by at least 2 dB at one of
    /// the frequencies a listener would notice. Near-copies were the reason
    /// the old list of fourteen read as "all the same".
    #[test]
    fn no_two_presets_sound_alike() {
        let probes = [50.0, 100.0, 250.0, 500.0, 1_000.0, 2_500.0, 4_000.0, 8_000.0, 12_000.0];
        let presets = eq_presets();
        for (i, a) in presets.iter().enumerate() {
            for b in &presets[i + 1..] {
                let widest = probes
                    .iter()
                    .map(|&hz| {
                        (boombox_dsp::response_db(&a.eq, hz, 48_000.0)
                            - boombox_dsp::response_db(&b.eq, hz, 48_000.0))
                        .abs()
                    })
                    .fold(0.0f32, f32::max);
                assert!(widest >= 2.0, "{} and {} differ by only {widest:.1} dB", a.key, b.key);
            }
        }
    }

    #[test]
    fn old_microphone_eq_migrates_to_flat() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        fs::write(
            &path,
            r#"{
                "version": 2,
                "mic": { "eq": {
                    "enabled": true,
                    "bands": [
                        { "kind": "peak", "frequency_hz": 1000, "gain_db": 9, "q": 1, "enabled": true }
                    ]
                } }
            }"#,
        )
        .unwrap();
        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded.version, CONFIG_VERSION);
        assert_eq!(loaded.mic.eq, EqSettings::flat());
    }

    #[test]
    fn match_key_uses_the_file_name() {
        assert_eq!(match_key_for("/usr/bin/firefox", "Firefox"), "firefox");
        assert_eq!(match_key_for("C:\\Games\\Game.exe", "Game"), "game.exe");
        assert_eq!(match_key_for("", "VLC media player"), "vlc media player");
    }

    #[test]
    fn old_default_light_cleaning_migrates_to_off() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        fs::write(
            &path,
            r#"{
                "version": 1,
                "mic": { "voice": { "mode": "light", "strength": 0.89 } }
            }"#,
        )
        .unwrap();
        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded.version, CONFIG_VERSION);
        assert_eq!(loaded.mic.voice.mode, boombox_dsp::VoiceMode::Microphone);
        assert!(!loaded.mic.voice.denoise);
    }

    #[test]
    fn the_five_old_mic_modes_load_as_the_two_new_ones() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let cases = [
            ("off", boombox_dsp::VoiceMode::Microphone, false),
            ("light", boombox_dsp::VoiceMode::Microphone, true),
            ("strong", boombox_dsp::VoiceMode::MyVoice, false),
            ("isolate", boombox_dsp::VoiceMode::MyVoice, false),
            ("target", boombox_dsp::VoiceMode::MyVoice, false),
        ];
        for (old, mode, denoise) in cases {
            fs::write(
                &path,
                format!(r#"{{ "version": 6, "mic": {{ "voice": {{ "mode": "{old}" }} }} }}"#),
            )
            .unwrap();
            let loaded = Config::load(&path).unwrap();
            assert_eq!(loaded.mic.voice.mode, mode, "{old}");
            assert_eq!(loaded.mic.voice.denoise, denoise, "{old}");
            loaded.save(&path).unwrap();
            let again = Config::load(&path).unwrap();
            assert_eq!(again.mic.voice.mode, mode, "{old} after a save");
            assert_eq!(again.mic.voice.denoise, denoise, "{old} after a save");
        }
    }

    #[test]
    fn the_first_build_gate_and_mute_are_retired() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            r#"{
                "silence_apps": true,
                "mic": { "gate": {
                    "enabled": true,
                    "threshold_db": -42.0,
                    "range_db": -80.0,
                    "attack_ms": 4.0,
                    "release_ms": 80.0
                } }
            }"#,
        )
        .unwrap();
        let loaded = Config::load(&path).unwrap();
        assert!(!loaded.silence_apps);
        assert!(!loaded.mic.gate.enabled);
        assert_eq!(loaded.mic.gate.range_db, -20.0);
    }

    #[test]
    fn windows_logs_go_under_localappdata() {
        let local = std::path::Path::new(r"C:\Users\A\AppData\Local");
        let dir = super::resolve_log_dir(true, Some(local), None, None, std::path::Path::new("."));
        assert_eq!(dir, local.join("Boom-Box").join("logs"));
        let roaming = std::path::Path::new(r"C:\Users\A\AppData\Roaming");
        let fallback =
            super::resolve_log_dir(true, None, Some(roaming), None, std::path::Path::new("."));
        assert_eq!(fallback, roaming.join("Boom-Box").join("logs"));
        let linux =
            super::resolve_log_dir(false, None, None, None, std::path::Path::new("/home/a"));
        assert_eq!(linux, std::path::PathBuf::from("/home/a/.local/state/boombox"));
    }
}

#[cfg(test)]
mod migration_tests {
    use super::*;

    #[test]
    fn old_keel_settings_are_copied_once_and_never_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("keel").join("config.json");
        let new = dir.path().join("boombox").join("config.json");
        std::fs::create_dir_all(old.parent().unwrap()).unwrap();
        std::fs::write(&old, b"{\"mic\":{}}").unwrap();
        assert!(copy_legacy_config(&old, &new).unwrap());
        assert_eq!(std::fs::read(&new).unwrap(), b"{\"mic\":{}}");
        std::fs::write(&new, b"newer").unwrap();
        assert!(!copy_legacy_config(&old, &new).unwrap());
        assert_eq!(std::fs::read(&new).unwrap(), b"newer");
        assert!(old.exists());
    }
}