// Copyright (C) 2026 BoomBox contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Decisions the Windows mixer can make without talking to Windows.
//!
//! The COM calls live behind `cfg(windows)`. These functions are the part
//! that can be tested on any machine: which channel a program belongs on,
//! how a device id is wrapped for the per-app endpoint API, and which
//! installed devices look like a cable the user added themselves.

use std::collections::{HashMap, HashSet, VecDeque};

use boombox_config::Pin;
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
/// `playing` means a render session was seen. Call apps are captured even
/// when they are only running, so a push-to-talk blip does not have to wait
/// for the next session poll and a loopback client that is still starting.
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
const CLOCK_HIGH_WATER_FRAMES: usize = CLOCK_TARGET_FRAMES * 2;
const CLOCK_TAIL_FRAMES: u32 = 480;
const CLOCK_REPRIME_FRAMES: usize = 96;
const CLOCK_MAX_DRIFT: f64 = 0.005;
const CLOCK_DRIFT_GAIN: f64 = 0.0025;
const CLOCK_DEADBAND_FRAMES: isize = 16;
// Gap concealment: when the source runs dry, keep playing a short loop of what
// was just heard and fade it out.
const CONCEAL_HISTORY: usize = 512;
const CONCEAL_LOOP: usize = 240;

pub struct ClockBuffer {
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
}

impl ClockBuffer {
    pub fn new(consumer: Consumer<f32>, drift_enabled: bool) -> Self {
        Self {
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
        }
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
                self.drops += drop_frames as u64;
            }
        }

        let available_frames = (available + usize::from(self.pending_left.is_some())) / 2;
        if self.drift_enabled {
            let delta = available_frames as isize - self.target as isize;
            let error = if delta.abs() <= CLOCK_DEADBAND_FRAMES {
                0.0
            } else {
                delta as f64 / self.target as f64
            };
            let wanted = (1.0 + (error * CLOCK_DRIFT_GAIN).clamp(-CLOCK_MAX_DRIFT, CLOCK_MAX_DRIFT))
                .clamp(1.0 - CLOCK_MAX_DRIFT, 1.0 + CLOCK_MAX_DRIFT);
            self.ratio = (self.ratio + (wanted - self.ratio) * CLOCK_DRIFT_GAIN)
                .clamp(1.0 - CLOCK_MAX_DRIFT, 1.0 + CLOCK_MAX_DRIFT);
        } else {
            self.ratio = 1.0;
        }

        let Ok(chunk) = self.consumer.read_chunk(available) else {
            self.reset_interpolation();
            output.fill(0.0);
            return 0;
        };
        let (first, second) = chunk.as_slices();
        let mut first = first;
        let mut second = second;
        let mut pending_left = self.pending_left.take();
        let mut consumed = 0;
        let mut pop_sample = || {
            if let Some((sample, rest)) = first.split_first() {
                first = rest;
                consumed += 1;
                return Some(*sample);
            }
            if let Some((sample, rest)) = second.split_first() {
                second = rest;
                consumed += 1;
                return Some(*sample);
            }
            None
        };
        let mut next_frame = || {
            let left = match pending_left.take() {
                Some(left) => left,
                None => pop_sample()?,
            };
            let Some(right) = pop_sample() else {
                pending_left = Some(left);
                return None;
            };
            Some([left, right])
        };

        let mut underrun = false;
        if self.primed && self.exhausted {
            if available_frames >= self.reprime {
                if let Some(frame) = next_frame() {
                    self.current = frame;
                    self.position = 0.0;
                    self.tail_left = 0;
                    if let Some(next) = next_frame() {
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
                if let Some(current) = next_frame() {
                    self.current = current;
                    self.position = 0.0;
                    if let Some(next) = next_frame() {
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
            let t = self.position as f32;
            let left = self.current[0] + (self.next[0] - self.current[0]) * t;
            let right = self.current[1] + (self.next[1] - self.current[1]) * t;
            output[written * 2] = left;
            output[written * 2 + 1] = right;
            self.history[self.history_at] = [left, right];
            self.history_at = (self.history_at + 1) % CONCEAL_HISTORY;
            self.last_output = [left, right];
            written += 1;
            self.position += self.ratio;
            while self.position >= 1.0 {
                self.position -= 1.0;
                self.current = self.next;
                if let Some(next) = next_frame() {
                    self.next = next;
                } else {
                    self.next = self.current;
                    self.position = 0.0;
                    self.exhausted = true;
                    break;
                }
            }
        }

        drop(next_frame);
        drop(pop_sample);
        chunk.commit(consumed);
        self.pending_left = pending_left;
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

    pub fn queued_frames(&self) -> usize {
        (self.consumer.slots() + usize::from(self.pending_left.is_some())) / 2
    }

    pub fn reset(&mut self) {
        while self.consumer.pop().is_ok() {}
        self.pending_left = None;
        self.ratio = 1.0;
        self.reset_interpolation();
    }

    fn reset_interpolation(&mut self) {
        self.position = 0.0;
        self.current = [0.0; 2];
        self.next = [0.0; 2];
        self.last_output = [0.0; 2];
        self.primed = false;
        self.exhausted = false;
        self.tail_left = 0;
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
        if !(candidate.playing || boombox_engine::is_chat_app(&candidate.match_key)) {
            continue;
        }
        if seen.insert(candidate.pid) {
            chosen.push((candidate.pid, channel));
        }
    }
    chosen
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

#[cfg(test)]
mod tests {
    use super::*;
    use boombox_config::RouteTarget;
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

    fn prime(producer: &mut Producer<f32>, left: f32, right: f32) {
        for _ in 0..CLOCK_REPRIME_FRAMES {
            producer.push(left).unwrap();
            producer.push(right).unwrap();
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
        assert_eq!(clock.read(&mut output), 1);
        assert!(clock.ratio > 1.0);
        assert!(clock.ratio <= 1.0 + CLOCK_MAX_DRIFT);

        let (mut producer, consumer) = RingBuffer::new(CLOCK_REPRIME_FRAMES * 2 + 8);
        prime(&mut producer, 0.0, 0.0);
        let mut clock = ClockBuffer::new(consumer, true);
        let mut output = [0.0; 2];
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
