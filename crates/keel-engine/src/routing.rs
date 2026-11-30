// Copyright (C) 2026 Boom-Box contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Decides which virtual device each playing application should be moved to.
//!
//! This is a pure function. The audio backend asks, then performs the moves.
//! Remembered pins win. When a pin is missing and the "send unknown apps to
//! Game" switch is on, the app is sent to the game channel.

use boombox_config::{Pin, RouteTarget};

use crate::devices;

#[derive(Clone, Debug, PartialEq)]
pub struct LiveApp {
    pub index: u32,
    pub label: String,
    pub binary: String,
    pub match_key: String,
    /// Name of the device the application is currently playing into.
    pub sink_name: String,
    pub pid: Option<u32>,
    /// Peak of what Boom-Box actually captured from this program, before the fader.
    pub capture_peak: f32,
    /// Capture device this process has opened, when Boom-Box can see it.
    pub capture_input: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MoveRequest {
    pub index: u32,
    pub sink_name: String,
}

pub fn sink_for(target: RouteTarget, output_device: &str) -> Option<String> {
    match target {
        RouteTarget::Game => Some(devices::GAME.to_string()),
        RouteTarget::Chat => Some(devices::CHAT.to_string()),
        RouteTarget::Media => Some(devices::MEDIA.to_string()),
        RouteTarget::Aux => Some(devices::AUX.to_string()),
        RouteTarget::Direct => {
            if output_device.is_empty() || devices::is_ours(output_device) {
                None
            } else {
                Some(output_device.to_string())
            }
        }
    }
}

pub fn plan_moves(
    pins: &[Pin],
    apps: &[LiveApp],
    output_device: &str,
    route_unassigned_to_game: bool,
    our_pid: u32,
) -> Vec<MoveRequest> {
    let mut moves = Vec::new();
    for app in apps {
        if is_our_app(app.pid, our_pid, &app.label, &app.binary) {
            continue;
        }
        let desired = if let Some(pin) = pins
            .iter()
            .find(|pin| pin.match_key.eq_ignore_ascii_case(&app.match_key))
        {
            sink_for(pin.target, output_device)
        } else {
            assigned_channel(&app.match_key, &[], route_unassigned_to_game)
                .and_then(RouteTarget::from_index)
                .and_then(|target| sink_for(target, output_device))
        };
        if let Some(sink) = desired {
            if app.sink_name != sink {
                moves.push(MoveRequest {
                    index: app.index,
                    sink_name: sink,
                });
            }
        }
    }
    moves
}

/// Which channel a program belongs on. A pin wins. Background tools stay off
/// a channel until someone pins them. Chat apps and players have a home.
/// Everything else goes to Game when the "send new apps to Game" switch is
/// on; otherwise it is left where the person put it.
pub fn assigned_channel(match_key: &str, pins: &[Pin], route_unassigned: bool) -> Option<usize> {
    if let Some(pin) = pins
        .iter()
        .find(|pin| pin.match_key.eq_ignore_ascii_case(match_key))
    {
        return pin.target.index();
    }
    let stem = stem_of(match_key);
    if is_audio_engine(match_key) || listed(stem, BACKGROUND) {
        return None;
    }
    if listed(stem, &["obs", "obs64", "obs32", "streamlabs obs"]) {
        return Some(3);
    }
    if listed(stem, CHAT_APPS) {
        return Some(1);
    }
    if listed(stem, MEDIA_APPS) {
        return Some(2);
    }
    if route_unassigned {
        Some(0)
    } else {
        None
    }
}

/// Discord, Teams, and the other call apps. Their short sounds (a push-to-talk
/// blip, a notification) have to be captured even when no long session is open.
pub fn is_chat_app(match_key: &str) -> bool {
    listed(stem_of(match_key), CHAT_APPS)
}

/// The Windows audio engine and other hosts. Capturing these feeds Boom-Box's own
/// output back into the mix.
pub fn is_audio_engine(match_key: &str) -> bool {
    listed(
        stem_of(match_key),
        &[
            "audiodg",
            "dwm",
            "csrss",
            "lsass",
            "svchost",
            "sihost",
            "taskhostw",
            "runtimebroker",
            "ctfmon",
            "boombox",
        ],
    )
}

fn listed(stem: &str, table: &[&str]) -> bool {
    table.iter().any(|name| stem.eq_ignore_ascii_case(name))
}

fn stem_of(match_key: &str) -> &str {
    let key = match_key.trim();
    let key = key.strip_suffix(".exe").unwrap_or(key);
    // Callers pass a lowercase match key. A mixed-case name still has to hit.
    // strip_suffix is case-sensitive, so also accept ".EXE".
    key.strip_suffix(".EXE").unwrap_or(key)
}

const BACKGROUND: &[&str] = &[
    "wallpaper64",
    "wallpaper32",
    "steamwebhelper",
    "steamservice",
    "steam",
    "audiodg",
    "dwm",
    "explorer",
    "searchhost",
    "shellexperiencehost",
    "startmenuexperiencehost",
    "textinputhost",
    "systemsettings",
    "gamebar",
    "gamebarftserver",
    "widgetboard",
    "widgets",
];

const CHAT_APPS: &[&str] = &[
    "discord",
    "teams",
    "ms-teams",
    "zoom",
    "skype",
    "slack",
    "telegram",
    "whatsapp",
    "mumble",
    "ts3client_win64",
    "ts3client_win32",
    "guilded",
    "element",
    "signal",
    "webex",
];

const MEDIA_APPS: &[&str] = &[
    "firefox",
    "chrome",
    "msedge",
    "brave",
    "opera",
    "vivaldi",
    "spotify",
    "vlc",
    "mpv",
    "mpc-hc64",
    "musicbee",
    "foobar2000",
    "itunes",
    "potplayer",
    "winamp",
];

/// Call apps keep the playback device selected inside the app unless a pin
/// turns that off. Other programs are moved to the silent sink.
pub fn leaves_device_alone(match_key: &str, pins: &[Pin]) -> bool {
    if let Some(pin) = pins
        .iter()
        .find(|pin| pin.match_key.eq_ignore_ascii_case(match_key))
    {
        return pin.leave_device;
    }
    listed(stem_of(match_key), CHAT_APPS)
}

pub fn is_our_app(pid: Option<u32>, our_pid: u32, label: &str, binary: &str) -> bool {
    if pid == Some(our_pid) {
        return true;
    }
    let file = binary.rsplit(['/', '\\']).next().unwrap_or(binary);
    if file.eq_ignore_ascii_case("boombox") {
        return true;
    }
    label.eq_ignore_ascii_case("Boom-Box")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(index: u32, key: &str, sink: &str) -> LiveApp {
        LiveApp {
            index,
            label: key.to_string(),
            binary: key.to_string(),
            match_key: key.to_string(),
            sink_name: sink.to_string(),
            pid: Some(4000 + index),
            capture_peak: 0.0,
            capture_input: String::new(),
        }
    }

    #[test]
    fn a_pin_moves_the_app_and_a_correct_sink_is_left_alone() {
        let pins = vec![Pin {
            match_key: "firefox".into(),
            label: "Firefox".into(),
            target: RouteTarget::Chat,
            leave_device: true,
            mic_cleaner: "app".into(),
        }];
        let apps = vec![
            app(1, "firefox", devices::GAME),
            app(2, "firefox", devices::CHAT),
        ];
        let moves = plan_moves(&pins, &apps, "hw", true, 1);
        assert_eq!(
            moves,
            vec![MoveRequest {
                index: 1,
                sink_name: devices::CHAT.into(),
            }]
        );
    }

    #[test]
    fn unassigned_apps_follow_the_switch() {
        let apps = vec![app(7, "game.exe", "speakers")];
        let moves = plan_moves(&[], &apps, "speakers", true, 1);
        assert_eq!(moves[0].sink_name, devices::GAME);
        // With the switch off the app stays where it is, so the person can
        // route it by hand instead of having every new program captured.
        let moves = plan_moves(&[], &apps, "speakers", false, 1);
        assert!(moves.is_empty());
    }

    #[test]
    fn chat_and_players_have_a_home_and_wallpaper_does_not() {
        assert_eq!(assigned_channel("discord.exe", &[], true), Some(1));
        assert_eq!(assigned_channel("firefox", &[], true), Some(2));
        assert_eq!(assigned_channel("wallpaper64.exe", &[], true), None);
        assert_eq!(assigned_channel("steamwebhelper.exe", &[], true), None);
        let pins = vec![Pin {
            match_key: "wallpaper64.exe".into(),
            label: "Wallpaper".into(),
            target: RouteTarget::Aux,
            leave_device: false,
            mic_cleaner: "app".into(),
        }];
        assert_eq!(assigned_channel("wallpaper64.exe", &pins, true), Some(3));
        assert_eq!(assigned_channel("audiodg.exe", &[], true), None);
        assert_eq!(assigned_channel("Discord.exe", &[], false), Some(1));
        assert!(leaves_device_alone("discord.exe", &[]));
        assert!(!leaves_device_alone("firefox", &[]));
        let hands_off = vec![Pin {
            match_key: "discord.exe".into(),
            label: "Discord".into(),
            target: RouteTarget::Chat,
            leave_device: true,
            mic_cleaner: "app".into(),
        }];
        assert!(leaves_device_alone("Discord.exe", &hands_off));
        let allow = vec![Pin {
            match_key: "discord.exe".into(),
            label: "Discord".into(),
            target: RouteTarget::Chat,
            leave_device: false,
            mic_cleaner: "app".into(),
        }];
        assert!(!leaves_device_alone("discord.exe", &allow));
    }

    #[test]
    fn direct_pin_uses_the_hardware_output_and_refuses_a_loop() {
        let pins = vec![Pin {
            match_key: "music".into(),
            label: "Music".into(),
            target: RouteTarget::Direct,
            leave_device: true,
            mic_cleaner: "app".into(),
        }];
        let apps = vec![app(3, "music", devices::MEDIA)];
        let moves = plan_moves(&pins, &apps, "speakers", true, 1);
        assert_eq!(moves[0].sink_name, "speakers");

        // Pointing "direct" at one of our own devices would feed the mix back
        // into itself. There is nothing safe to do, so we do not move it.
        let moves = plan_moves(&pins, &apps, devices::GAME, false, 1);
        assert!(moves.is_empty());
    }

    #[test]
    fn our_own_streams_are_never_moved() {
        let mut ours = app(9, "boombox", "speakers");
        ours.pid = Some(42);
        ours.label = "Boom-Box output".into();
        ours.binary = "boombox".into();
        ours.match_key = "boombox".into();
        let moves = plan_moves(&[], &[ours], "speakers", true, 42);
        assert!(moves.is_empty());

        let mut named = app(10, "something", "speakers");
        named.pid = Some(99);
        named.label = "Boom-Box".into();
        named.binary.clear();
        named.match_key = "boombox".into();
        let moves = plan_moves(&[], &[named], "speakers", true, 1);
        assert!(moves.is_empty());
    }

    #[test]
    fn call_apps_are_recognised_by_their_exe() {
        assert!(is_chat_app("Discord.EXE"));
        assert!(is_chat_app("ts3client_win64.exe"));
        assert!(!is_chat_app("firefox.exe"));
    }

    #[test]
    fn a_pin_can_send_an_unknown_program_to_game() {
        let pins = vec![Pin {
            match_key: "elitedangerous64.exe".into(),
            label: "Elite Dangerous".into(),
            target: RouteTarget::Game,
            leave_device: false,
            mic_cleaner: "app".into(),
        }];
        assert_eq!(
            assigned_channel("EliteDangerous64.EXE", &pins, false),
            Some(0)
        );
    }
}
