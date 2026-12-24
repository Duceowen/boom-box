// Copyright (C) 2026 BoomBox contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Decisions the Windows mixer can make without talking to Windows.
//!
//! The COM calls live behind `cfg(windows)`. These functions are the part
//! that can be tested on any machine: which channel a program belongs on,
//! how a device id is wrapped for the per-app endpoint API, and which
//! installed devices look like a cable the user added themselves.

use std::collections::{HashMap, HashSet, VecDeque};

use boombox_config::{Pin, RouteTarget};
use rtrb::{Consumer, Producer};

/// Render-endpoint interface id Windows uses when a per-app default is stored.
pub const RENDER_INTERFACE_GUID: &str = "{e6327cad-dcec-4949-ae8a-991e976a79d2}";

/// WinRT class that owns the undocumented per-app endpoint settings.
pub const POLICY_CLASS: &str = "Windows.Media.Internal.AudioPolicyConfig";

/// Interface id used on Windows 10 21H2 and Windows 11.
pub const POLICY_IID_CURRENT: &str = "ab3d4648-e242-459f-b02f-541c70306324";

/// Interface id used on older Windows 10 builds. Same method slot, different id.
pub const POLICY_IID_DOWNLEVEL: &str = "2a59116d-6c4f-45e0-a74f-707e3fef9258";

/// `IUnknown` (3) + `IInspectable` (3) + 19 internal methods.
/// `SetPersistedDefaultAudioEndpoint` is the next slot.
pub const POLICY_SET_SLOT: usize = 25;

/// Where a captured program should be mixed, if BoomBox should capture it at all.
pub fn channel_for(match_key: &str, pins: &[Pin], route_unassigned: bool) -> Option<usize> {
    boombox_engine::assigned_channel(match_key, pins, route_unassigned)
}

/// A process the Windows mixer might capture.
///
/// `playing` means a render session was seen. Programs that [`stays_captured`]
/// are captured even when they are only running.
#[derive(Clone, Debug)]
pub struct CaptureCandidate {
    pub pid: u32,
    pub match_key: String,
    pub playing: bool,
}

// Keep only a small clock buffer. 4096 frames at 48 kHz was ~85 ms of
// deliberate buffering, which is plainly audible as lag and echo when gaming.
// 256 frames is ~5.3 ms; the drift controller below still absorbs small clock
// differences between the capture and render devices.
const CLOCK_TARGET_FRAMES: usize = 256;
/// App audio cushion, counted before a 480-frame read. It starts where a
/// bursty virtual device was measured to settle (25 ms left after a read),
/// may shrink to 15 ms for an app that sends evenly, and grows to 45 ms.
pub const APP_CUSHION_FRAMES: usize = 1_680;
pub const APP_CUSHION_MIN_FRAMES: usize = 1_200;
pub const APP_CUSHION_MAX_FRAMES: usize = 2_640;
/// Above twice the target, the excess is dropped (see `read`).
#[cfg(test)]
const CLOCK_HIGH_WATER_FRAMES: usize = CLOCK_TARGET_FRAMES * 2;
const CLOCK_TAIL_FRAMES: u32 = 480;
const CLOCK_REPRIME_FRAMES: usize = 96;
const CLOCK_MAX_DRIFT: f64 = 0.005;
/// The speed follows a smoothed cushion level (about a quarter second, so the
/// 10 ms packet steps do not wobble it), in two parts: a quick part, where a
/// cushion half empty asks for half the allowed correction, and a learned part
/// that keeps a steady drift. The old controller had only a slow quick part
/// and never asked for more than 0.25%; an app 1.7% slow kept running it dry,
/// and each refill made the cushion look full again: crackle.
const CLOCK_LEVEL_SMOOTHING: f64 = 0.02;
const CLOCK_QUICK: f64 = 1.0;
const CLOCK_LEARN: f64 = 0.0075;
const CLOCK_DEADBAND_FRAMES: isize = 16;
// Gap concealment: when the source runs dry, keep playing a short loop of what
// was just heard and fade it out.
const CONCEAL_HISTORY: usize = 512;
const CONCEAL_LOOP: usize = 240;

/// Input frames each output frame is worked out from.
const TAPS: usize = 16;
/// Of those, how many come before `current`.
const TAPS_BEFORE: usize = TAPS / 2 - 1;
/// Read positions worked out between two input frames.
const PHASES: usize = 512;

/// Weights for reading between samples: a windowed sinc. The straight line
/// between two samples this replaces lost up to 2 dB at 10 kHz and 6 dB at
/// 16 kHz, coming and going as the clocks slid past each other, and the
/// microphone passes through two of these: a dull, telephone-like voice.
fn sinc_table() -> &'static [[f32; TAPS]] {
    static TABLE: std::sync::OnceLock<Vec<[f32; TAPS]>> = std::sync::OnceLock::new();
    TABLE.get_or_init(|| {
        (0..=PHASES)
            .map(|phase| {
                let offset = phase as f64 / PHASES as f64;
                let weights: [f64; TAPS] = std::array::from_fn(|tap| {
                    let x = tap as f64 - TAPS_BEFORE as f64 - offset;
                    let angle = std::f64::consts::PI * x;
                    let sinc = if x.abs() < 1.0e-9 { 1.0 } else { angle.sin() / angle };
                    let edge = (angle / (TAPS / 2) as f64).cos();
                    sinc * (0.5 + 0.5 * edge)
                });
                // The same total at every position, or steady sound would ripple.
                let total: f64 = weights.iter().sum();
                std::array::from_fn(|tap| (weights[tap] / total) as f32)
            })
            .collect()
    })
}

/// The sound at the read position, between `current` and `next`.
fn between(
    table: &[[f32; TAPS]],
    past: &[[f32; 2]; TAPS_BEFORE],
    current: [f32; 2],
    next: [f32; 2],
    position: f64,
    source: &FrameSource,
) -> [f32; 2] {
    if position == 0.0 {
        return current;
    }
    let at = position * PHASES as f64;
    let phase = (at as usize).min(PHASES - 1);
    let part = (at - phase as f64) as f32;
    let (low, high) = (&table[phase], &table[phase + 1]);
    let mut out = [0.0f32; 2];
    let mut newest = next;
    for tap in 0..TAPS {
        let frame = if tap < TAPS_BEFORE {
            past[tap]
        } else if tap == TAPS_BEFORE {
            current
        } else {
            // Past the end of the queue the last frame is held.
            if tap > TAPS_BEFORE + 1 {
                newest = source.peek(tap - TAPS_BEFORE - 2).unwrap_or(newest);
            }
            newest
        };
        let weight = low[tap] + (high[tap] - low[tap]) * part;
        out[0] += frame[0] * weight;
        out[1] += frame[1] * weight;
    }
    out
}

/// The queued samples being read, in stereo frames. `pending` is a left
/// sample whose right half had not arrived last time.
struct FrameSource<'a> {
    first: &'a [f32],
    second: &'a [f32],
    pending: Option<f32>,
    consumed: usize,
}

impl FrameSource<'_> {
    fn sample(&self, ahead: usize) -> Option<f32> {
        let at = self.consumed + ahead;
        self.first.get(at).or_else(|| self.second.get(at - self.first.len())).copied()
    }

    /// The frame `ahead` of the next one, without taking it.
    fn peek(&self, ahead: usize) -> Option<[f32; 2]> {
        match self.pending {
            Some(left) if ahead == 0 => Some([left, self.sample(0)?]),
            Some(_) => Some([self.sample(ahead * 2 - 1)?, self.sample(ahead * 2)?]),
            None => Some([self.sample(ahead * 2)?, self.sample(ahead * 2 + 1)?]),
        }
    }

    fn take(&mut self) -> Option<[f32; 2]> {
        if let Some(frame) = self.peek(0) {
            self.consumed += 2 - usize::from(self.pending.take().is_some());
            return Some(frame);
        }
        if self.pending.is_none() {
            if let Some(left) = self.sample(0) {
                self.pending = Some(left);
                self.consumed += 1;
            }
        }
        None
    }
}

pub struct ClockBuffer {
    /// The frames played before `current`, oldest first.
    past: [[f32; 2]; TAPS_BEFORE],
    table: &'static [[f32; TAPS]],
    consumer: Consumer<f32>,
    position: f64,
    current: [f32; 2],
    next: [f32; 2],
    last_output: [f32; 2],
    primed: bool,
    exhausted: bool,
    tail_left: u32,
    pending_left: Option<f32>,
    ratio: f64,
    underruns: u64,
    drops: u64,
    drift_enabled: bool,
    history: [[f32; 2]; CONCEAL_HISTORY],
    history_at: usize,
    tail_total: u32,
    target: usize,
    reprime: usize,
    max_drift: f64,
    /// Smoothed cushion level in frames; None until the first read.
    level: Option<f64>,
    /// The steady speed offset learned for this source.
    learned: f64,
    /// Adaptive cushion: the most it may grow to (0: fixed), where it started,
    /// and frames played since the last gap.
    grow_to: usize,
    base_target: usize,
    clean_frames: usize,
    /// The last shrink was less than a minute ago.
    just_shrank: bool,
}

const CLOCK_GROW_STEP: usize = 240;
const CLOCK_SHRINK_AFTER_FRAMES: usize = 48_000 * 60;

impl ClockBuffer {
    pub fn new(consumer: Consumer<f32>, drift_enabled: bool) -> Self {
        Self {
            past: [[0.0; 2]; TAPS_BEFORE],
            table: sinc_table(),
            consumer,
            position: 0.0,
            current: [0.0; 2],
            next: [0.0; 2],
            last_output: [0.0; 2],
            primed: false,
            exhausted: false,
            tail_left: 0,
            pending_left: None,
            ratio: 1.0,
            underruns: 0,
            drops: 0,
            drift_enabled,
            history: [[0.0; 2]; CONCEAL_HISTORY],
            history_at: 0,
            tail_total: 0,
            target: CLOCK_TARGET_FRAMES,
            reprime: CLOCK_REPRIME_FRAMES,
            max_drift: CLOCK_MAX_DRIFT,
            level: None,
            learned: 0.0,
            grow_to: 0,
            base_target: CLOCK_TARGET_FRAMES,
            clean_frames: 0,
            just_shrank: false,
        }
    }

    /// Let the cushion grow by 5 ms, up to `max` frames, each time the source
    /// runs dry while playing, and shrink 5 ms back toward the starting size
    /// after each minute without a gap. A source that sends evenly keeps the
    /// short delay; one that sends in bursts (a virtual device was measured
    /// leaving 30 ms holes) stops clicking after a gap or two.
    /// It starts at the `with_target` size and never shrinks below `min`. If
    /// a gap comes within a minute of a shrink, the size before that shrink
    /// becomes the new floor, so a source that needs it does not click once a
    /// minute while the cushion keeps trying to get smaller.
    pub fn with_adaptive_target(mut self, min: usize, max: usize) -> Self {
        self.base_target = min.max(CLOCK_TARGET_FRAMES).min(self.target);
        self.grow_to = max.max(self.target);
        self
    }

    /// The cushion size in frames, counted before a read.
    pub fn target_frames(&self) -> usize {
        self.target
    }

    /// Allow a wider speed correction. App audio taken from a virtual device
    /// was measured drifting up to 1.7% from the headphones.
    pub fn with_max_drift(mut self, max: f64) -> Self {
        self.max_drift = max.clamp(0.0, 0.05);
        self
    }

    /// Keep a deeper cushion. The microphone is read in whole blocks, so a
    /// shallow queue ran dry a frame or two short and left a click.
    pub fn with_target(mut self, frames: usize) -> Self {
        self.target = frames.max(CLOCK_TARGET_FRAMES);
        self.reprime = self.target;
        self
    }

    pub fn read(&mut self, output: &mut [f32]) -> usize {
        let frames = output.len() / 2;
        if frames == 0 {
            output.fill(0.0);
            return 0;
        }

        let was_playing = self.primed;
        let mut available = self.consumer.slots();
        let pending_samples = usize::from(self.pending_left.is_some());
        let available_frames = (available + pending_samples) / 2;
        if available_frames > self.target * 2 {
            let drop_frames = available_frames - self.target;
            let drop_samples = drop_frames * 2 - pending_samples;
            if let Ok(chunk) = self.consumer.read_chunk(drop_samples) {
                chunk.commit_all();
                available -= drop_samples;
                self.pending_left = None;
                self.reset_interpolation();
                self.ratio = 1.0;
                self.level = None;
                self.drops += drop_frames as u64;
            }
        }

        let available_frames = (available + usize::from(self.pending_left.is_some())) / 2;
        if self.drift_enabled && !self.primed {
            // Filling up (at the start or after a gap): learn nothing while
            // waiting. The smoothed level is kept across a gap: restarting it
            // from the refilled (fuller than usual) cushion made a slow source
            // look fast, so the speed went the wrong way and the gaps came
            // faster (a wireless mic ticking every two seconds).
        } else if self.drift_enabled {
            let level = self.level.get_or_insert(available_frames as f64);
            *level += (available_frames as f64 - *level) * CLOCK_LEVEL_SMOOTHING;
            let delta = *level - self.target as f64;
            let error = if delta.abs() <= CLOCK_DEADBAND_FRAMES as f64 {
                0.0
            } else {
                delta / self.target as f64
            };
            let max = self.max_drift;
            self.learned = (self.learned + error * CLOCK_LEARN * max).clamp(-max, max);
            self.ratio = (1.0 + error * CLOCK_QUICK * max + self.learned).clamp(1.0 - max, 1.0 + max);
        } else {
            self.ratio = 1.0;
        }

        let Ok(chunk) = self.consumer.read_chunk(available) else {
            self.reset_interpolation();
            output.fill(0.0);
            return 0;
        };
        let (first, second) = chunk.as_slices();
        let mut source = FrameSource { first, second, pending: self.pending_left.take(), consumed: 0 };

        let mut underrun = false;
        if self.primed && self.exhausted {
            if available_frames >= self.reprime {
                if let Some(frame) = source.take() {
                    self.past = [frame; TAPS_BEFORE];
                    self.current = frame;
                    self.position = 0.0;
                    self.tail_left = 0;
                    if let Some(next) = source.take() {
                        self.next = next;
                        self.exhausted = false;
                    } else {
                        self.next = frame;
                        self.last_output = frame;
                        self.exhausted = true;
                    }
                }
            }
        }
        if !self.primed {
            if available_frames >= self.reprime {
                if let Some(current) = source.take() {
                    self.past = [current; TAPS_BEFORE];
                    self.current = current;
                    self.position = 0.0;
                    if let Some(next) = source.take() {
                        self.next = next;
                        self.exhausted = false;
                    } else {
                        self.next = current;
                        self.last_output = current;
                        self.exhausted = true;
                    }
                    self.primed = true;
                } else {
                    underrun = true;
                }
            } else {
                underrun = true;
            }
        }

        let mut written = 0;
        while !underrun && written < frames {
            if self.exhausted {
                if self.tail_left == 0 {
                    self.tail_left = CLOCK_TAIL_FRAMES;
                    self.tail_total = 0;
                }
                let gain = self.tail_left as f32 / CLOCK_TAIL_FRAMES as f32;
                let start = self.history_at + CONCEAL_HISTORY - CONCEAL_LOOP;
                let slot = (start + (self.tail_total as usize % CONCEAL_LOOP)) % CONCEAL_HISTORY;
                let held = self.history[slot];
                output[written * 2] = held[0] * gain;
                output[written * 2 + 1] = held[1] * gain;
                self.tail_total += 1;
                written += 1;
                self.tail_left -= 1;
                if self.tail_left == 0 {
                    underrun = true;
                }
                continue;
            }
            let [left, right] = between(self.table, &self.past, self.current, self.next, self.position, &source);
            output[written * 2] = left;
            output[written * 2 + 1] = right;
            self.history[self.history_at] = [left, right];
            self.history_at = (self.history_at + 1) % CONCEAL_HISTORY;
            self.last_output = [left, right];
            written += 1;
            self.position += self.ratio;
            while self.position >= 1.0 {
                self.position -= 1.0;
                self.past.rotate_left(1);
                self.past[TAPS_BEFORE - 1] = self.current;
                self.current = self.next;
                if let Some(next) = source.take() {
                    self.next = next;
                } else {
                    self.next = self.current;
                    self.position = 0.0;
                    self.exhausted = true;
                    break;
                }
            }
        }

        let consumed = source.consumed;
        self.pending_left = source.pending;
        chunk.commit(consumed);
        if self.grow_to > 0 {
            if underrun && was_playing {
                self.target = (self.target + CLOCK_GROW_STEP).min(self.grow_to);
                self.reprime = self.target;
                self.clean_frames = 0;
                if self.just_shrank {
                    self.base_target = self.target;
                    self.just_shrank = false;
                }
            } else if !underrun {
                self.clean_frames += frames;
                if self.clean_frames >= CLOCK_SHRINK_AFTER_FRAMES {
                    self.just_shrank = self.target > self.base_target;
                    self.target = self.target.saturating_sub(CLOCK_GROW_STEP).max(self.base_target);
                    self.reprime = self.target;
                    self.clean_frames = 0;
                }
            }
        }
        if underrun && was_playing && self.drift_enabled {
            // Running dry is the plainest sign the source is slower than us:
            // count it as an empty cushion.
            self.level = Some(0.0);
        }
        if underrun {
            self.underruns += 1;
            self.reset_interpolation();
            output[written * 2..].fill(0.0);
            return written;
        } else if output.len() % 2 == 1 {
            output[output.len() - 1] = 0.0;
        }
        written
    }

    pub fn take_underruns(&mut self) -> u64 {
        std::mem::take(&mut self.underruns)
    }

    pub fn take_drops(&mut self) -> u64 {
        std::mem::take(&mut self.drops)
    }

    /// The current speed correction, in percent (negative: playing slower).
    pub fn speed_offset_percent(&self) -> f64 {
        (self.ratio - 1.0) * 100.0
    }

    pub fn queued_frames(&self) -> usize {
        (self.consumer.slots() + usize::from(self.pending_left.is_some())) / 2
    }

    pub fn reset(&mut self) {
        while self.consumer.pop().is_ok() {}
        self.pending_left = None;
        self.ratio = 1.0;
        self.level = None;
        self.learned = 0.0;
        self.reset_interpolation();
    }

    fn reset_interpolation(&mut self) {
        self.position = 0.0;
        self.past = [[0.0; 2]; TAPS_BEFORE];
        self.current = [0.0; 2];
        self.next = [0.0; 2];
        self.last_output = [0.0; 2];
        self.primed = false;
        self.exhausted = false;
        self.tail_left = 0;
    }
}

/// True for programs captured for as long as they run, playing or not: call
/// apps, and anything the person put on a channel. Windows drops a quiet
/// program's session after a few minutes. Waiting for the next one means a
/// session poll plus a loopback client that is still starting, and a
/// half-second alert is over by then.
pub fn stays_captured(match_key: &str, pins: &[Pin]) -> bool {
    boombox_engine::is_chat_app(match_key)
        || pins
            .iter()
            .any(|pin| pin.match_key.eq_ignore_ascii_case(match_key) && pin.target.index().is_some())
}

/// Script and shell hosts. One name stands for many unrelated programs, so
/// none of them is remembered.
const HOSTS: &[&str] = &[
    "python", "pythonw", "py", "java", "javaw", "node", "powershell", "pwsh", "cmd", "conhost", "wscript",
    "cscript", "rundll32", "mshta", "msiexec", "setup", "installer",
];

/// Automatic channels kept. The oldest is dropped past this.
const AUTO_LIMIT: usize = 100;

/// True when a program looks like a game: it sits in a game library, or the
/// scan of installed games found its name. A path Windows will not show
/// belongs to a protected process, which is nearly always a game.
pub fn looks_like_game(binary: &str, match_key: &str, known_games: &[String]) -> bool {
    if binary.trim().is_empty() {
        return true;
    }
    let path = binary.replace('/', "\\").to_ascii_lowercase();
    if path.contains("\\wallpaper_engine\\") {
        return false;
    }
    let folders: Vec<&str> = path.split('\\').rev().skip(1).collect();
    let in_library = path.contains("\\steamapps\\common\\")
        || folders.iter().any(|folder| {
            matches!(
                *folder,
                "games" | "xboxgames" | "modifiablewindowsapps" | "epic games" | "gog games" | "riot games" | "ea games"
            )
        });
    // The launchers live beside the games they start.
    let launcher = folders.iter().any(|folder| matches!(*folder, "launcher" | "riot client"));
    (in_library && !launcher) || is_known_game(match_key, known_games)
}

/// Puts a program that made a sound on a channel until the person assigns it:
/// players and OBS where they always go, games on Game, the rest on Aux.
/// Returns true when it was new.
pub fn auto_assign(auto: &mut Vec<Pin>, pins: &[Pin], match_key: &str, label: &str, binary: &str, known_games: &[String]) -> bool {
    let key = match_key.trim().to_ascii_lowercase();
    let stem = key.strip_suffix(".exe").unwrap_or(&key);
    let known = |list: &[Pin]| list.iter().any(|pin| pin.match_key.eq_ignore_ascii_case(&key));
    if key.is_empty()
        || known(pins)
        || known(auto)
        || HOSTS.contains(&stem)
        || boombox_engine::is_chat_app(&key)
        // Background tools stay off every channel until someone pins them.
        || channel_for(&key, &[], true).is_none()
    {
        return false;
    }
    let target = match channel_for(&key, &[], false).and_then(RouteTarget::from_index) {
        Some(home) => home,
        None if looks_like_game(binary, &key, known_games) => RouteTarget::Game,
        None => RouteTarget::Aux,
    };
    if auto.len() >= AUTO_LIMIT {
        auto.remove(0);
    }
    auto.push(auto_pin(key, label.to_string(), target));
    true
}

/// Moves programs from Aux to Game once the scan of installed games knows
/// them. Only automatic choices are in `auto`. Returns true when one moved.
pub fn move_found_games(auto: &mut [Pin], known_games: &[String]) -> bool {
    let mut moved = false;
    for pin in auto.iter_mut().filter(|pin| pin.target == RouteTarget::Aux) {
        // Programs with a home of their own (OBS) stay there.
        if channel_for(&pin.match_key, &[], false).is_none() && is_known_game(&pin.match_key, known_games) {
            pin.target = RouteTarget::Game;
            moved = true;
        }
    }
    moved
}

fn is_known_game(match_key: &str, known_games: &[String]) -> bool {
    let stem = match_key.strip_suffix(".exe").unwrap_or(match_key);
    known_games.iter().any(|game| game.eq_ignore_ascii_case(stem))
}

fn auto_pin(match_key: String, label: String, target: RouteTarget) -> Pin {
    Pin { match_key, label, target, leave_device: false, mic_cleaner: "app".into() }
}

/// One line per program: name, channel number, label.
pub fn format_auto(auto: &[Pin]) -> String {
    auto.iter()
        .filter_map(|pin| {
            let label = pin.label.replace(['\t', '\r', '\n'], " ");
            Some(format!("{}\t{}\t{label}\n", pin.match_key, pin.target.index()?))
        })
        .collect()
}

/// Lines that make no sense are skipped.
pub fn parse_auto(text: &str) -> Vec<Pin> {
    let mut auto: Vec<Pin> = Vec::new();
    for line in text.lines() {
        let mut parts = line.splitn(3, '\t');
        let key = parts.next().unwrap_or_default().trim().to_ascii_lowercase();
        let target = parts.next().and_then(|n| n.trim().parse().ok()).and_then(RouteTarget::from_index);
        let Some(target) = target else { continue };
        if key.is_empty() || auto.len() >= AUTO_LIMIT || auto.iter().any(|pin| pin.match_key == key) {
            continue;
        }
        let label = parts.next().map(str::trim).filter(|label| !label.is_empty()).unwrap_or(&key).to_string();
        auto.push(auto_pin(key, label, target));
    }
    auto
}

/// A capture takes in everything a program started. When a launcher that was
/// put on Aux automatically has started a game, the pair goes to Game.
pub fn follow_started_games(
    chosen: &mut [(u32, usize)],
    candidates: &[CaptureCandidate],
    parents: &HashMap<u32, u32>,
    auto: &[Pin],
) {
    let games: HashSet<u32> = chosen.iter().filter(|(_, channel)| *channel == 0).map(|(pid, _)| *pid).collect();
    if games.is_empty() {
        return;
    }
    for (pid, channel) in chosen.iter_mut().filter(|(_, channel)| *channel == 3) {
        let automatic = candidates
            .iter()
            .find(|candidate| candidate.pid == *pid)
            .is_some_and(|candidate| auto.iter().any(|pin| pin.match_key.eq_ignore_ascii_case(&candidate.match_key)));
        if automatic && process_tree_members(*pid, parents).iter().any(|member| games.contains(member)) {
            *channel = 0;
        }
    }
}

/// Pids to manage, in candidate order, one entry per pid.
pub fn capture_plan(
    candidates: &[CaptureCandidate],
    pins: &[Pin],
    route_unassigned: bool,
) -> Vec<(u32, usize)> {
    let mut chosen: Vec<(u32, usize)> = Vec::new();
    let mut seen = HashSet::new();
    for candidate in candidates {
        let Some(channel) = channel_for(&candidate.match_key, pins, route_unassigned) else {
            continue;
        };
        if !(candidate.playing || stays_captured(&candidate.match_key, pins)) {
            continue;
        }
        if seen.insert(candidate.pid) {
            chosen.push((candidate.pid, channel));
        }
    }
    chosen
}

/// Drops quiet programs that started a program belonging somewhere else.
///
/// A capture takes in the whole process tree, so holding on to a quiet
/// launcher would also take the game it started, on the launcher's channel.
/// Call apps are kept: they were always captured while quiet.
pub fn release_quiet_launchers(
    chosen: &mut Vec<(u32, usize)>,
    candidates: &[CaptureCandidate],
    parents: &HashMap<u32, u32>,
    pins: &[Pin],
    route_unassigned: bool,
) {
    let kept: HashSet<u32> = candidates
        .iter()
        .filter(|candidate| candidate.playing || boombox_engine::is_chat_app(&candidate.match_key))
        .map(|candidate| candidate.pid)
        .collect();
    chosen.retain(|(pid, channel)| {
        if kept.contains(pid) {
            return true;
        }
        let tree: HashSet<u32> = process_tree_members(*pid, parents).into_iter().collect();
        !candidates.iter().any(|candidate| {
            candidate.pid != *pid
                && tree.contains(&candidate.pid)
                && channel_for(&candidate.match_key, pins, route_unassigned) != Some(*channel)
        })
    });
}

pub fn capture_roots(chosen: &[(u32, usize)], parents: &HashMap<u32, u32>) -> Vec<(u32, usize)> {
    let selected: HashSet<u32> = chosen.iter().map(|(pid, _)| *pid).collect();
    chosen
        .iter()
        .copied()
        .filter(|(pid, _)| capture_root_for(*pid, &selected, parents) == *pid)
        .collect()
}

pub fn capture_root_for(pid: u32, selected: &HashSet<u32>, parents: &HashMap<u32, u32>) -> u32 {
    let mut current = pid;
    let mut seen = HashSet::new();
    while seen.insert(current) {
        let Some(parent) = parents.get(&current).copied() else {
            break;
        };
        if parent == 0 || !selected.contains(&parent) {
            break;
        }
        current = parent;
    }
    current
}

pub fn process_tree_members(root: u32, parents: &HashMap<u32, u32>) -> Vec<u32> {
    let mut members = vec![root];
    let mut changed = true;
    while changed {
        changed = false;
        for (pid, parent) in parents {
            if *parent != 0 && members.contains(parent) && !members.contains(pid) {
                members.push(*pid);
                changed = true;
            }
        }
    }
    members.sort_unstable();
    members
}

/// The processes moved together for an app captured at `root`: the app and
/// its children, never `own_pid` (Boom-Box) or anything that started it.
pub fn park_members(root: u32, parents: &HashMap<u32, u32>, own_pid: u32) -> Vec<u32> {
    let mut protected = HashSet::new();
    let mut current = own_pid;
    while protected.insert(current) {
        match parents.get(&current).copied() {
            Some(parent) if parent != 0 => current = parent,
            _ => break,
        }
    }
    process_tree_members(root, parents)
        .into_iter()
        .filter(|pid| !protected.contains(pid))
        .collect()
}

pub fn push_pending(pending: &mut VecDeque<f32>, incoming: &[f32], producer: &mut Producer<f32>) {
    pending.extend(
        incoming
            .iter()
            .map(|s| if s.is_finite() { *s } else { 0.0 }),
    );
    let ready = (producer.slots() & !1).min(pending.len() & !1);
    let written = {
        let (pushed, _) = producer.push_partial_slice(&pending.make_contiguous()[..ready]);
        pushed.len()
    };
    pending.drain(..written);
    trim_pending(pending);
}

fn trim_pending(pending: &mut VecDeque<f32>) {
    const CAP: usize = 4_800;
    if pending.len() > CAP {
        let drop = ((pending.len() - CAP + 1) / 2) * 2;
        pending.drain(..drop);
    }
}

/// An endpoint the person is not listening to. Programs can render here so the
/// headset does not also play their untreated copy. Process loopback still
/// hears them, because that capture follows the process, not the endpoint.
pub fn suggest_silent_sink<'a>(names: &'a [(&'a str, &'a str)], avoid: &[&str]) -> Option<&'a str> {
    let mut best: Option<(&str, i32)> = None;
    for (id, name) in names {
        if avoid.iter().any(|skip| *skip == *id) {
            continue;
        }
        let score = silent_sink_score(name);
        if score <= 0 {
            continue;
        }
        if best.map(|(_, current)| score > current).unwrap_or(true) {
            best = Some((*id, score));
        }
    }
    best.map(|(id, _)| id)
}

fn silent_sink_score(name: &str) -> i32 {
    let name = name.to_ascii_lowercase();
    if name.contains("virtual audio device")
        || name.contains("game")
        || name.contains("voice")
        || name.contains("earphone")
        || name.contains("headphone")
        || name.contains("microphone")
        || name.contains("mic)")
    {
        return -1;
    }
    if name.contains("streaming speakers") {
        return 80;
    }
    if name.contains("hdmi") || name.contains("display") || name.contains("monitor") {
        return 70;
    }
    if name.contains("high definition audio") || name.contains("nvidia") {
        return 60;
    }
    // A normal speaker or DAC stays available for a channel output, not as the
    // automatic silent sink.
    0
}

/// The per-app API wants the endpoint id inside a fixed device path.
pub fn wrap_render_device_id(mmdevice_id: &str) -> String {
    format!(r"\\?\SWD#MMDEVAPI#{mmdevice_id}#{RENDER_INTERFACE_GUID}")
}

/// A device the user installed, which can hide the untreated copy of a program.
///
/// This only recognises names. It does not download or bundle anything.
pub fn looks_like_user_cable(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [
        "vb-audio",
        "vb-cable",
        "cable output",
        "cable input",
        "virtual audio cable",
    ]
    .iter()
    .any(|hint| lower.contains(hint))
}

/// The device an endpoint belongs to: the text in its name's last
/// parentheses. "CABLE Input (VB-Audio Virtual Cable)" → "VB-Audio Virtual Cable".
pub fn endpoint_adapter(name: &str) -> Option<&str> {
    let open = name.rfind('(')?;
    let close = name[open..].find(')')? + open;
    let inner = name[open + 1..close].trim();
    (!inner.is_empty()).then_some(inner)
}

/// Whether two endpoint names belong to the same device.
pub fn same_adapter(a: &str, b: &str) -> bool {
    matches!((endpoint_adapter(a), endpoint_adapter(b)), (Some(x), Some(y)) if x.eq_ignore_ascii_case(y))
}

/// The recording side of a virtual cable, given its playback side's name and
/// the recording endpoints as `(id, name)`. Other programs select this one as
/// "the microphone": what Boom-Box plays into "CABLE Input" comes out of
/// "CABLE Output". With several recording endpoints on the same device, the
/// one named like the playback side with Input → Output wins; otherwise none.
pub fn cable_capture_for<'a>(render_name: &str, captures: &'a [(String, String)]) -> Option<&'a str> {
    let same: Vec<&(String, String)> = captures
        .iter()
        .filter(|(_, name)| same_adapter(name, render_name))
        .collect();
    if same.len() == 1 {
        return Some(same[0].0.as_str());
    }
    let wanted = render_name.replacen(" Input", " Output", 1).to_ascii_lowercase();
    same.iter()
        .find(|(_, name)| name.to_ascii_lowercase() == wanted)
        .map(|(id, _)| id.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use boombox_config::RouteTarget;

    fn endpoints(names: &[&str]) -> Vec<(String, String)> {
        names.iter().enumerate().map(|(i, name)| (format!("id{i}"), name.to_string())).collect()
    }

    #[test]
    fn a_cable_s_recording_side_is_found_by_its_device() {
        let captures = endpoints(&[
            "Headset Microphone (A50 Mic)",
            "Voicemeeter Out B2 (VB-Audio Voicemeeter VAIO)",
            "Voicemeeter Out A1 (VB-Audio Voicemeeter VAIO)",
            "CABLE Output (VB-Audio Virtual Cable)",
            "CABLE-A Output (VB-Audio Cable A)",
        ]);
        assert_eq!(cable_capture_for("CABLE Input (VB-Audio Virtual Cable)", &captures), Some("id3"));
        assert_eq!(cable_capture_for("CABLE-A Input (VB-Audio Cable A)", &captures), Some("id4"));
        // Several recording endpoints on one device and none named to match.
        assert_eq!(cable_capture_for("Voicemeeter Input (VB-Audio Voicemeeter VAIO)", &captures), None);
        assert_eq!(cable_capture_for("Headphones (A50 Game)", &captures), None);
        assert!(same_adapter("Voicemeeter Input (VB-Audio Voicemeeter VAIO)", "Voicemeeter Out B2 (VB-Audio Voicemeeter VAIO)"));
        assert!(!same_adapter("Headphones (A50 Game)", "Headset Microphone (A50 Mic)"));
        assert_eq!(endpoint_adapter("No parentheses"), None);
    }
    use rtrb::RingBuffer;

    fn pin(key: &str, target: RouteTarget) -> Pin {
        Pin {
            match_key: key.into(),
            label: key.into(),
            target,
            leave_device: true,
            mic_cleaner: "app".into(),
        }
    }

    #[test]
    fn unassigned_programs_follow_the_switch() {
        assert_eq!(channel_for("game.exe", &[], true), Some(0));
        assert_eq!(channel_for("game.exe", &[], false), None);
    }

    #[test]
    fn a_direct_pin_is_not_captured() {
        let pins = vec![pin("music.exe", RouteTarget::Direct)];
        assert_eq!(channel_for("music.exe", &pins, true), None);
    }

    #[test]
    fn a_chat_pin_wins_over_the_default() {
        let pins = vec![pin("talk.exe", RouteTarget::Chat)];
        assert_eq!(channel_for("TALK.EXE", &pins, true), Some(1));
    }

    #[test]
    fn device_ids_are_wrapped_for_the_per_app_api() {
        let wrapped = wrap_render_device_id("{0.0.1.00000000}.{abc}");
        assert!(wrapped.starts_with(r"\\?\SWD#MMDEVAPI#"));
        assert!(wrapped.contains("{0.0.1.00000000}.{abc}"));
        assert!(wrapped.ends_with(RENDER_INTERFACE_GUID));
    }

    #[test]
    fn parking_never_takes_boombox_or_what_started_it() {
        // explorer 1 -> shell 2 -> boom-box 3; shell 2 -> tool 4 -> helper 5
        let parents: HashMap<u32, u32> = [(1, 0), (2, 1), (3, 2), (4, 2), (5, 4)].into_iter().collect();
        assert_eq!(park_members(4, &parents, 3), vec![4, 5]);
        // Even if an app's group were rooted above Boom-Box, it is left out.
        assert_eq!(park_members(1, &parents, 3), vec![4, 5]);
    }

    #[test]
    fn cable_names_are_recognised_without_matching_ordinary_headsets() {
        assert!(looks_like_user_cable(
            "CABLE Input (VB-Audio Virtual Cable)"
        ));
        assert!(!looks_like_user_cable("Speakers (USB AUDIO DAC)"));
        assert!(!looks_like_user_cable("Streaming Speakers"));
        assert!(!looks_like_user_cable("Something Virtual Audio Device"));
        assert!(!looks_like_user_cable("Headphones (Realtek)"));
    }

    #[test]
    fn a_monitor_or_streaming_endpoint_can_be_the_silent_sink() {
        let devices = [
            ("game", "Headphones (Game)"),
            ("voice", "Headset Earphone (Voice)"),
            ("dac", "Speakers (USB AUDIO DAC)"),
            ("hdmi", "4 - Panel (AMD High Definition Audio Device)"),
            ("stream", "Speakers (Streaming Speakers)"),
            ("suite", "Mix (Virtual Audio Device)"),
        ];
        assert_eq!(suggest_silent_sink(&devices, &["game"]), Some("stream"));
        let no_stream = [devices[0], devices[1], devices[2], devices[3], devices[5]];
        assert_eq!(suggest_silent_sink(&no_stream, &[]), Some("hdmi"));
    }

    #[test]
    fn the_policy_method_slot_skips_the_runtime_preamble() {
        assert_eq!(3 + 3 + 19, POLICY_SET_SLOT);
    }

    #[test]
    fn a_call_app_is_captured_before_it_opens_a_session() {
        let candidates = vec![
            CaptureCandidate {
                pid: 5,
                match_key: "discord.exe".into(),
                playing: false,
            },
            CaptureCandidate {
                pid: 9,
                match_key: "game.exe".into(),
                playing: false,
            },
            CaptureCandidate {
                pid: 9,
                match_key: "game.exe".into(),
                playing: true,
            },
        ];
        let plan = capture_plan(&candidates, &[], true);
        assert_eq!(plan, vec![(5, 1), (9, 0)]);
    }

    fn candidate(pid: u32, key: &str, playing: bool) -> CaptureCandidate {
        CaptureCandidate { pid, match_key: key.into(), playing }
    }

    #[test]
    fn an_assigned_program_is_captured_while_it_is_quiet() {
        let candidates = [
            candidate(5, "alerts.exe", false),
            candidate(6, "direct.exe", false),
            candidate(7, "other.exe", false),
        ];
        let pins = vec![pin("Alerts.exe", RouteTarget::Media), pin("direct.exe", RouteTarget::Direct)];
        assert_eq!(capture_plan(&candidates, &pins, true), vec![(5, 2)]);
        assert_eq!(capture_plan(&candidates, &[], true), vec![]);
    }

    fn released(candidates: &[CaptureCandidate], pins: &[Pin]) -> Vec<(u32, usize)> {
        // launcher 10 -> game 11
        let parents = HashMap::from([(10, 1), (11, 10)]);
        let mut chosen = capture_plan(candidates, pins, true);
        release_quiet_launchers(&mut chosen, candidates, &parents, pins, true);
        chosen
    }

    #[test]
    fn a_quiet_launcher_does_not_take_its_game_to_its_own_channel() {
        let aux = pin("launcher.exe", RouteTarget::Aux);
        let quiet = candidate(10, "launcher.exe", false);
        let game = candidate(11, "game.exe", true);
        assert_eq!(released(&[quiet.clone()], &[aux.clone()]), vec![(10, 3)]);
        assert_eq!(released(&[game.clone(), quiet.clone()], &[aux.clone()]), vec![(11, 0)]);
        // A game sent straight to the headphones is not taken either.
        let direct = pin("game.exe", RouteTarget::Direct);
        assert_eq!(released(&[game.clone(), quiet.clone()], &[aux.clone(), direct]), vec![]);
        // On the same channel there is nothing to protect.
        let same = pin("launcher.exe", RouteTarget::Game);
        assert_eq!(released(&[game.clone(), quiet], &[same]), vec![(11, 0), (10, 0)]);
        // A launcher that is playing is captured as before.
        let loud = candidate(10, "launcher.exe", true);
        assert_eq!(released(&[game, loud], &[aux]), vec![(11, 0), (10, 3)]);
    }

    #[test]
    fn games_are_told_from_other_programs() {
        let known = vec!["elitedangerous64".to_string()];
        let game = |path: &str, key: &str| looks_like_game(path, key, &known);
        assert!(game(r"D:\SteamLibrary\steamapps\common\Thing\Binaries\Win64\thing.exe", "thing.exe"));
        assert!(game(r"C:\Program Files\Epic Games\Thing\thing.exe", "thing.exe"));
        assert!(game(r"E:\Games\Old\old.exe", "old.exe"));
        assert!(game(r"C:\Elsewhere\EliteDangerous64.exe", "elitedangerous64.exe"));
        assert!(game("", "protected.exe"));
        assert!(!game(r"C:\Program Files (x86)\EDMarketConnector\EDMarketConnector.exe", "edmarketconnector.exe"));
        assert!(!game(r"C:\Program Files (x86)\Epic Games\Launcher\Portal\EpicGamesLauncher.exe", "epicgameslauncher.exe"));
        assert!(!game(r"D:\SteamLibrary\steamapps\common\wallpaper_engine\bin\ui32.exe", "ui32.exe"));
        // A program merely named like a library folder is not in one.
        assert!(!game(r"C:\Tools\games", "games"));
    }

    #[test]
    fn a_new_program_is_put_on_a_channel_once() {
        let mut auto = Vec::new();
        let pins = vec![pin("mine.exe", RouteTarget::Chat)];
        let mut add = |key: &str, path: &str| auto_assign(&mut auto, &pins, key, key, path, &[]);
        assert!(add("EDMarketConnector.exe", r"C:\Apps\EDMarketConnector.exe"));
        assert!(!add("edmarketconnector.exe", r"C:\Apps\EDMarketConnector.exe"));
        assert!(add("thing.exe", r"E:\Games\thing.exe"));
        assert!(add("vlc.exe", r"C:\Apps\vlc.exe"));
        // Already assigned, a call app, a background tool, a script host.
        for key in ["mine.exe", "discord.exe", "steam.exe", "python.exe"] {
            assert!(!add(key, r"C:\Apps\x.exe"), "{key}");
        }
        let channels: Vec<_> = auto.iter().map(|pin| (pin.match_key.as_str(), pin.target.index().unwrap())).collect();
        assert_eq!(channels, vec![("edmarketconnector.exe", 3), ("thing.exe", 0), ("vlc.exe", 2)]);
        // It is captured while quiet from then on.
        assert_eq!(capture_plan(&[candidate(5, "edmarketconnector.exe", false)], &auto, true), vec![(5, 3)]);
        // And it survives a restart.
        assert_eq!(parse_auto(&format_auto(&auto)), auto);
        assert_eq!(parse_auto("nonsense\n\t3\tx\na.exe\t9\tA\n"), vec![]);
        for n in 0..150 {
            auto_assign(&mut auto, &[], &format!("app{n}.exe"), "", r"C:\a.exe", &[]);
        }
        assert_eq!(auto.len(), AUTO_LIMIT);
    }

    #[test]
    fn a_game_the_scan_finds_later_moves_from_aux_to_game() {
        let mut auto = parse_auto("newgame.exe\t3\tN\nalerts.exe\t3\tA\nobs64.exe\t3\tO\n");
        let known = vec!["newgame".to_string(), "obs64".to_string()];
        assert!(move_found_games(&mut auto, &known));
        let channels: Vec<_> = auto.iter().map(|pin| pin.target.index().unwrap()).collect();
        assert_eq!(channels, vec![0, 3, 3]);
        assert!(!move_found_games(&mut auto, &known));
    }

    #[test]
    fn the_persons_own_choice_beats_the_automatic_one() {
        let auto = parse_auto("alerts.exe\t3\tAlerts\n");
        let mut pins = vec![pin("alerts.exe", RouteTarget::Direct)];
        pins.extend(auto);
        assert_eq!(channel_for("alerts.exe", &pins, true), None);
        assert_eq!(capture_plan(&[candidate(5, "alerts.exe", false)], &pins, true), vec![]);
    }

    #[test]
    fn an_automatic_launcher_goes_to_game_with_the_game_it_started() {
        let auto = parse_auto("launcher.exe\t3\tL\ngame.exe\t0\tG\n");
        let parents = HashMap::from([(10, 1), (11, 10)]);
        let both = [candidate(10, "launcher.exe", true), candidate(11, "game.exe", true)];
        let mut chosen = capture_plan(&both, &auto, true);
        follow_started_games(&mut chosen, &both, &parents, &auto);
        assert_eq!(chosen, vec![(10, 0), (11, 0)]);
        // On its own it stays on Aux, and a channel the person chose is kept.
        let mut chosen = capture_plan(&both[..1], &auto, true);
        follow_started_games(&mut chosen, &both, &parents, &auto);
        assert_eq!(chosen, vec![(10, 3)]);
        let mut chosen = vec![(10, 3), (11, 0)];
        follow_started_games(&mut chosen, &both, &parents, &[]);
        assert_eq!(chosen, vec![(10, 3), (11, 0)]);
    }

    #[test]
    fn overlapping_process_trees_use_one_capture_root() {
        let chosen = vec![(11, 1), (12, 1), (10, 1), (20, 2), (21, 2)];
        let parents = HashMap::from([(11, 10), (12, 10), (21, 20)]);
        let roots = capture_roots(&chosen, &parents);
        assert_eq!(roots, vec![(10, 1), (20, 2)]);
        assert_eq!(process_tree_members(10, &parents), vec![10, 11, 12]);
    }

    #[test]
    fn clock_buffer_keeps_stereo_frames_aligned() {
        let (mut producer, consumer) = RingBuffer::new(4_096);
        for _ in 0..2_048 {
            producer.push(0.25).unwrap();
            producer.push(-0.5).unwrap();
        }
        let mut clock = ClockBuffer::new(consumer, true);
        let mut output = vec![9.0; 512];
        assert_eq!(clock.read(&mut output), 256);
        assert!(output
            .chunks_exact(2)
            .all(|frame| { (frame[0] - 0.25).abs() < 1.0e-6 && (frame[1] + 0.5).abs() < 1.0e-6 }));
    }

    /// An app measured feeding 47,174 frames a second into 48,000-a-second
    /// headphones. With 10 ms packets in and 256-frame reads out, the cushion
    /// must settle and never run dry.
    /// Returns the gaps heard after `settle` seconds of a `seconds` run.
    fn run_slow_source(clock: &mut ClockBuffer, producer: &mut Producer<f32>, seconds: usize, settle: usize) -> u64 {
        let mut made = 0.0f64;
        let mut sent = 0usize;
        // Boom-Box reads 480 frames every 10 ms.
        let mut output = vec![0.0; 960];
        let mut underruns = 0;
        // Packets as measured: up to 2 ms late, and about every 2 s one 22 ms
        // late (32 ms after the one before, the worst seen on Steam's device).
        let mut seed = 12_345u32;
        let mut late = 0usize;
        // Step in 1/48000 s.
        for tick in 0..seconds * 48_000 {
            made += 47_174.0 / 48_000.0;
            if made as usize >= sent + 480 + late {
                for _ in 0..480 {
                    let _ = producer.push(0.1);
                    let _ = producer.push(0.1);
                }
                sent += 480;
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                late = if (seed >> 4) % 200 == 0 { 1_056 } else { (seed >> 8) as usize % 96 };
            }
            if tick % 480 == 479 {
                clock.read(&mut output);
                let gaps = clock.take_underruns();
                if tick >= settle * 48_000 {
                    underruns += gaps;
                }
            }
        }
        underruns
    }

    #[test]
    fn an_app_running_1_7_percent_slow_does_not_crackle() {
        let (mut producer, consumer) = RingBuffer::new(48_000);
        let mut clock = ClockBuffer::new(consumer, true)
            .with_target(APP_CUSHION_FRAMES)
            .with_adaptive_target(APP_CUSHION_MIN_FRAMES, APP_CUSHION_MAX_FRAMES)
            .with_max_drift(0.02);
        // It settles in a few seconds; a minute later it tries a smaller
        // cushion, which may click once and sets the floor. Then silence.
        assert_eq!(run_slow_source(&mut clock, &mut producer, 400, 250), 0);
        assert!(clock.target_frames() <= APP_CUSHION_MAX_FRAMES);
        // Late packets wobble the speed a little around the app's real rate.
        assert!((clock.ratio - 47_174.0 / 48_000.0).abs() < 0.002, "speed {}", clock.ratio);
    }

    #[test]
    fn the_old_settings_crackle_on_the_same_app() {
        // 720 before a 480-frame read, and the old 0.5% range.
        let (mut producer, consumer) = RingBuffer::new(48_000);
        let mut clock = ClockBuffer::new(consumer, true).with_target(720);
        assert!(run_slow_source(&mut clock, &mut producer, 30, 10) > 10);
    }

    /// A microphone that delivers evenly, 10 ms packets, `percent` slow.
    fn run_slow_mic(clock: &mut ClockBuffer, percent: f64, seconds: usize) -> u64 {
        let (mut producer, consumer) = RingBuffer::new(48_000);
        std::mem::swap(&mut clock.consumer, &mut { consumer });
        let mut output = vec![0.0; 960];
        let mut owed = 0.0f64;
        let mut underruns = 0;
        for read in 0..seconds * 100 {
            owed += 480.0 * (1.0 - percent / 100.0);
            while owed >= 1.0 {
                let _ = producer.push(0.1);
                let _ = producer.push(0.1);
                owed -= 1.0;
            }
            clock.read(&mut output);
            let gaps = clock.take_underruns();
            if read >= 10 * 100 {
                underruns += gaps;
            }
        }
        underruns
    }

    #[test]
    fn a_slow_mic_settles_after_its_first_gaps_instead_of_ticking() {
        // Before the fix, each refill restarted the level reading from a
        // fuller-than-usual cushion, so a slow source looked fast and the
        // speed ran the wrong way: a gap every couple of seconds, for hours.
        let (_, consumer) = RingBuffer::new(4);
        let mut clock = ClockBuffer::new(consumer, true).with_target(720).with_max_drift(0.02);
        assert_eq!(run_slow_mic(&mut clock, 0.9, 120), 0);
        let (_, consumer) = RingBuffer::new(4);
        let mut clock = ClockBuffer::new(consumer, true).with_target(720);
        assert_eq!(run_slow_mic(&mut clock, 0.4, 120), 0);
        assert!((clock.speed_offset_percent() + 0.4).abs() < 0.15, "speed {}", clock.speed_offset_percent());
    }

    #[test]
    fn a_fixed_15_ms_cushion_still_clicks_on_the_30_ms_holes() {
        let (mut producer, consumer) = RingBuffer::new(48_000);
        let mut clock = ClockBuffer::new(consumer, true).with_target(APP_CUSHION_MIN_FRAMES).with_max_drift(0.02);
        assert!(run_slow_source(&mut clock, &mut producer, 40, 20) > 0);
    }

    #[test]
    fn the_cushion_shrinks_back_once_the_source_is_steady() {
        let (mut producer, consumer) = RingBuffer::new(96_000);
        let mut clock = ClockBuffer::new(consumer, true)
            .with_target(APP_CUSHION_MAX_FRAMES)
            .with_adaptive_target(APP_CUSHION_MIN_FRAMES, APP_CUSHION_MAX_FRAMES);
        // A source in step with the headphones, sending evenly, for 7 minutes.
        let mut output = vec![0.0; 960];
        for read in 0..7 * 60 * 100 {
            for _ in 0..480 {
                let _ = producer.push(0.1);
                let _ = producer.push(0.1);
            }
            clock.read(&mut output);
            if read == 99 {
                // The first reads wait while the cushion fills.
                clock.take_underruns();
            }
        }
        assert_eq!(clock.take_underruns(), 0);
        assert_eq!(clock.target_frames(), APP_CUSHION_MAX_FRAMES - 6 * CLOCK_GROW_STEP);
    }

    #[test]
    fn a_gap_right_after_a_shrink_sets_a_floor() {
        let (mut producer, consumer) = RingBuffer::<f32>::new(96_000);
        let mut clock = ClockBuffer::new(consumer, true)
            .with_target(1_680)
            .with_adaptive_target(1_200, 2_640);
        let mut output = vec![0.0; 960];
        let mut shrunk_at = None;
        // Steady for a minute, until it shrinks; then the source stalls.
        for read in 0..20_000 {
            let stalled = shrunk_at.is_some_and(|at| read > at + 5 && read <= at + 12);
            if !stalled {
                for _ in 0..480 {
                    let _ = producer.push(0.1);
                    let _ = producer.push(0.1);
                }
            }
            clock.read(&mut output);
            if shrunk_at.is_none() && clock.target_frames() == 1_440 {
                shrunk_at = Some(read);
            }
            if shrunk_at.is_some_and(|at| read > at + 12) {
                break;
            }
        }
        assert!(shrunk_at.is_some(), "it shrank after a clean minute");
        assert_eq!(clock.target_frames(), 1_680, "the gap grew it back");
        assert_eq!(clock.base_target, 1_680, "and it will not try 1440 again");
    }

    fn prime(producer: &mut Producer<f32>, left: f32, right: f32) {
        for _ in 0..CLOCK_REPRIME_FRAMES {
            producer.push(left).unwrap();
            producer.push(right).unwrap();
        }
    }

    #[test]
    fn matching_two_clocks_keeps_the_treble() {
        // A source 0.3% fast, so the read position slides through every spot
        // between two samples. Straight lines lost 2 to 6 dB here.
        for freq in [1_000.0f64, 8_000.0, 12_000.0, 16_000.0] {
            let (mut producer, consumer) = RingBuffer::new(48_000);
            let mut clock = ClockBuffer::new(consumer, true).with_target(1_440);
            let mut sent = 0u64;
            let mut owed = 0.0f64;
            let mut out = vec![0.0f32; 960];
            let (mut quietest, mut loudest) = (f64::MAX, 0.0f64);
            for block in 0..600 {
                owed += 480.0 * 1.003 + if block == 0 { 1_440.0 } else { 0.0 };
                while owed >= 1.0 {
                    let s = (std::f64::consts::TAU * freq * sent as f64 / 48_000.0).sin() as f32 * 0.5;
                    let _ = producer.push(s);
                    let _ = producer.push(s);
                    sent += 1;
                    owed -= 1.0;
                }
                assert_eq!(clock.read(&mut out), 480);
                if block > 100 {
                    // Short stretches: the loss comes and goes with the position.
                    for piece in out.chunks(240) {
                        let power = piece.iter().map(|s| f64::from(*s).powi(2)).sum::<f64>() / piece.len() as f64;
                        quietest = quietest.min(power);
                        loudest = loudest.max(power);
                    }
                }
            }
            let db = |power: f64| 10.0 * (power / 0.125).log10();
            assert!(db(quietest) > -0.5 && db(loudest) < 0.5, "{freq} Hz: {:.2} to {:.2} dB", db(quietest), db(loudest));
        }
    }

    #[test]
    fn clock_buffer_fades_the_last_frame_before_zero_filling_an_underrun() {
        let (mut producer, consumer) = RingBuffer::new(CLOCK_REPRIME_FRAMES * 2 + 8);
        prime(&mut producer, 0.5, 0.25);
        let mut clock = ClockBuffer::new(consumer, true);
        let mut output =
            vec![9.0; (CLOCK_REPRIME_FRAMES + CLOCK_TAIL_FRAMES as usize + 4) * 2];
        let written = clock.read(&mut output);
        assert!(written > 0);
        // first frame is the valid sample
        assert!((output[0] - 0.5).abs() < 1e-6);
        assert!((output[1] - 0.25).abs() < 1e-6);
        // after written frames, remainder should be zero
        assert!(output[written * 2..].iter().all(|s| *s == 0.0));
        assert_eq!(clock.take_underruns(), 1);
    }

    #[test]
    fn clock_buffer_resets_interpolation_after_an_underrun() {
        let (mut producer, consumer) = RingBuffer::new(CLOCK_REPRIME_FRAMES * 2 + 8);
        prime(&mut producer, 0.5, 0.25);
        let mut clock = ClockBuffer::new(consumer, true);
        let mut output =
            vec![9.0; (CLOCK_REPRIME_FRAMES + CLOCK_TAIL_FRAMES as usize + 2) * 2];
        let written = clock.read(&mut output);
        assert!(written > 0);
        assert_eq!(clock.take_underruns(), 1);

        // A new program has to fill the reprime window before it is heard.
        prime(&mut producer, 0.75, -0.5);
        let mut output = [9.0; 2];
        assert_eq!(clock.read(&mut output), 1);
        assert_eq!(output, [0.75, -0.5]);
    }

    #[test]
    fn clock_buffer_continues_cleanly_across_a_callback_boundary() {
        let (mut producer, consumer) = RingBuffer::new(CLOCK_REPRIME_FRAMES * 2 + 8);
        prime(&mut producer, 1.0, 2.0);
        let mut clock = ClockBuffer::new(consumer, false);
        let mut first = [9.0; 2];
        assert_eq!(clock.read(&mut first), 1);
        assert_eq!(first, [1.0, 2.0]);

        // The next callback picks up the next frame without a gap or a repeat.
        let mut output = [9.0; 8];
        assert_eq!(clock.read(&mut output), 4);
        assert_eq!(output, [1.0, 2.0, 1.0, 2.0, 1.0, 2.0, 1.0, 2.0]);
    }

    #[test]
    fn clock_buffer_carries_an_unpaired_sample_without_splitting_stereo() {
        let (mut producer, consumer) = RingBuffer::new(CLOCK_REPRIME_FRAMES * 2 + 64);
        for _ in 0..CLOCK_REPRIME_FRAMES {
            producer.push(0.0).unwrap();
            producer.push(0.0).unwrap();
        }
        for sample in [1.0, 2.0, 3.0] {
            producer.push(sample).unwrap();
        }
        let mut clock = ClockBuffer::new(consumer, false);
        // Drain past the prime and the fade so only the odd sample is left.
        let mut output =
            vec![9.0; (CLOCK_REPRIME_FRAMES + CLOCK_TAIL_FRAMES as usize + 8) * 2];
        let written = clock.read(&mut output);
        assert!(written >= CLOCK_REPRIME_FRAMES);

        // The held sample pairs with the next left channel, never with itself.
        producer.push(4.0).unwrap();
        for _ in 0..CLOCK_REPRIME_FRAMES {
            producer.push(5.0).unwrap();
            producer.push(6.0).unwrap();
        }
        let mut output = [9.0; 2];
        assert_eq!(clock.read(&mut output), 1);
        assert_eq!(output, [3.0, 4.0]);
    }

    #[test]
    fn clock_buffer_reset_discards_queued_audio_and_tail_state() {
        let (mut producer, consumer) = RingBuffer::new(CLOCK_REPRIME_FRAMES * 2 + 16);
        prime(&mut producer, 0.5, 0.25);
        let mut clock = ClockBuffer::new(consumer, true);
        let mut output = [9.0; 2];
        assert_eq!(clock.read(&mut output), 1);
        assert_eq!(output, [0.5, 0.25]);

        producer.push(0.75).unwrap();
        producer.push(-0.5).unwrap();
        clock.reset();
        let mut output = [9.0; 4];
        assert_eq!(clock.read(&mut output), 0);
        assert_eq!(output, [0.0; 4]);

        // The discarded frames must not appear once the buffer is primed again.
        prime(&mut producer, 0.125, -0.25);
        let mut output = [9.0; 2];
        assert_eq!(clock.read(&mut output), 1);
        assert_eq!(output, [0.125, -0.25]);
    }

    #[test]
    fn clock_buffer_recovers_from_high_water_by_dropping_old_frames() {
        let total = CLOCK_HIGH_WATER_FRAMES + 32;
        let (mut producer, consumer) = RingBuffer::new(total * 2);
        for frame in 0..total {
            producer.push(frame as f32).unwrap();
            producer.push(frame as f32).unwrap();
        }
        let mut clock = ClockBuffer::new(consumer, true);
        let mut output = [9.0; 2];
        assert_eq!(clock.read(&mut output), 1);
        assert_eq!(output, [(total - CLOCK_TARGET_FRAMES) as f32; 2]);
    }

    #[test]
    fn clock_buffer_drift_correction_is_directional_and_bounded() {
        let (mut producer, consumer) = RingBuffer::new(16_384);
        for _ in 0..(CLOCK_TARGET_FRAMES + 128) {
            producer.push(0.0).unwrap();
            producer.push(0.0).unwrap();
        }
        let mut clock = ClockBuffer::new(consumer, true);
        let mut output = [0.0; 2];
        // The first read only starts playback; the speed moves from the next.
        assert_eq!(clock.read(&mut output), 1);
        assert_eq!(clock.ratio, 1.0);
        assert_eq!(clock.read(&mut output), 1);
        assert!(clock.ratio > 1.0);
        assert!(clock.ratio <= 1.0 + CLOCK_MAX_DRIFT);

        let (mut producer, consumer) = RingBuffer::new(CLOCK_REPRIME_FRAMES * 2 + 8);
        prime(&mut producer, 0.0, 0.0);
        let mut clock = ClockBuffer::new(consumer, true);
        let mut output = [0.0; 2];
        assert_eq!(clock.read(&mut output), 1);
        assert_eq!(clock.read(&mut output), 1);
        assert!(clock.ratio < 1.0);
        assert!(clock.ratio >= 1.0 - CLOCK_MAX_DRIFT);
    }

    #[test]
    fn push_pending_keeps_stereo_aligned_when_only_odd_slots_are_free() {
        let (mut producer, mut consumer) = RingBuffer::new(7);
        let mut pending = VecDeque::new();
        let burst = [0.25f32, 0.5, 0.75, 1.0, 1.25, 1.5, 1.75, 2.0];
        push_pending(&mut pending, &burst, &mut producer);
        assert_eq!(consumer.slots(), 6);
        assert_eq!(pending.len(), 2);
        for expected in &burst[..6] {
            assert_eq!(consumer.pop(), Ok(*expected));
        }

        push_pending(&mut pending, &[], &mut producer);
        assert!(pending.is_empty());
        for expected in &burst[6..] {
            assert_eq!(consumer.pop(), Ok(*expected));
        }
    }

    #[test]
    fn push_pending_preserves_order_across_pending_and_incoming() {
        let (mut producer, mut consumer) = RingBuffer::new(8);
        producer.push(8.0).unwrap();
        producer.push(9.0).unwrap();
        let mut pending = VecDeque::from([0.0, 1.0, 2.0, 3.0]);
        push_pending(&mut pending, &[4.0, 5.0, 6.0, 7.0], &mut producer);
        assert_eq!(pending, VecDeque::from([6.0, 7.0]));
        for expected in [8.0, 9.0, 0.0, 1.0, 2.0, 3.0, 4.0, 5.0] {
            assert_eq!(consumer.pop(), Ok(expected));
        }

        push_pending(&mut pending, &[], &mut producer);
        assert!(pending.is_empty());
        assert_eq!(consumer.pop(), Ok(6.0));
        assert_eq!(consumer.pop(), Ok(7.0));
    }

    #[test]
    fn push_pending_caps_backlog_on_stereo_boundaries() {
        let (mut producer, _consumer) = RingBuffer::new(2);
        producer.push(99.0).unwrap();
        producer.push(100.0).unwrap();
        let mut pending: VecDeque<f32> = (0..4_803).map(|sample| sample as f32).collect();
        push_pending(&mut pending, &[], &mut producer);
        assert_eq!(pending.len(), 4_799);
        assert_eq!(pending.front(), Some(&4.0));
        assert_eq!(pending.back(), Some(&4_802.0));
    }
}
