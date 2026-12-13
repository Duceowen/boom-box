//! Boom-Box's own devices: seven pretend USB sound cards served over USB/IP
//! (crate `boombox-vdev`) and attached with usbip-win2, so Windows' own USB
//! audio driver creates them. No driver of ours.
//!
//! - Speakers "Boom-Box Game", "Chat", "Media", "Aux": what programs play
//!   there is added to that channel, like a captured app.
//! - Speakers "Boom-Box Silent": dropped. A place to move apps to.
//! - Lines "Boom-Box Mic" and "Boom-Box Stream": the cleaned microphone and
//!   the stream mix, for other programs to record.
//!
//! The USB side runs on the system clock and the engine on the headphones'
//! clock, so each direction goes through a `ClockBuffer`, which follows the
//! small speed difference.
//!
//! usbip-win2 reconnects attached devices by itself, so when Boom-Box quits
//! the devices come back as soon as it runs again. They are only detached
//! when the setting is turned off.

use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use boombox_dsp::{SurroundToHeadphones, SURROUND_CHANNELS};
use boombox_vdev::attach;
use boombox_vdev::descriptors::{self, Flow};
use boombox_vdev::usbip::{self, Card, Port};
use rtrb::{Producer, RingBuffer};

use crate::winplan::ClockBuffer;

/// The USB/IP server's port, on 127.0.0.1 only. Not usbip's usual 3240, so
/// it does not clash with the `boombox-vdev` test tool.
pub const SERVER_PORT: u16 = 3241;
/// Half a second of stereo audio in each ring.
const RING_SAMPLES: usize = 48_000;
/// Speaker audio arrives in 10 ms requests: keep 20 ms ready, up to 60 ms.
const SPEAKER_CUSHION: usize = 960;
const SPEAKER_CUSHION_MAX: usize = 2_880;
/// Lines are read in 10 ms requests while the engine writes 8 ms blocks.
const LINE_CUSHION: usize = 1_440;
const LINE_CUSHION_MAX: usize = 2_880;

/// The four channels, in channel order, as Boom-Box names their speakers.
pub const CHANNEL_DEVICES: [&str; 4] = ["Boom-Box Game", "Boom-Box Chat", "Boom-Box Media", "Boom-Box Aux"];
pub const MIC_DEVICE: &str = "Boom-Box Mic";
pub const SILENT_DEVICE: &str = "Boom-Box Silent";

/// Whether a playback device's name ("Speakers (Boom-Box Chat)") is one of
/// the four channel speakers.
pub fn is_channel_speaker(name: &str) -> bool {
    CHANNEL_DEVICES.iter().any(|device| name.contains(&format!("({device})")))
}
fn clock_buffer(consumer: rtrb::Consumer<f32>, cushion: usize, max: usize) -> ClockBuffer {
    ClockBuffer::new(consumer, true)
        .with_target(cushion)
        .with_adaptive_target(cushion, max)
        .with_max_drift(0.02)
}

/// What a program plays into a channel speaker, on its way to the engine.
/// The engine works in stereo: 7.1 (Boom-Box Game) is turned into
/// headphone surround, or folded down, here.
struct SpeakerPort(Mutex<SpeakerState>);

struct SpeakerState {
    ring: Producer<f32>,
    channels: usize,
    surround: Option<(SurroundToHeadphones, Arc<AtomicBool>)>,
    wide: Vec<f32>,
    stereo: Vec<f32>,
}

impl SpeakerPort {
    #[cfg(test)]
    fn stereo(ring: Producer<f32>) -> Self {
        Self::new(ring, 2, None)
    }

    fn new(ring: Producer<f32>, channels: usize, spatial: Option<Arc<AtomicBool>>) -> Self {
        let surround = spatial
            .filter(|_| channels == SURROUND_CHANNELS)
            .map(|flag| (SurroundToHeadphones::new(), flag));
        Self(Mutex::new(SpeakerState { ring, channels, surround, wide: Vec::new(), stereo: Vec::new() }))
    }
}

impl Port for SpeakerPort {
    fn played(&self, bytes: &[u8]) {
        let Ok(mut guard) = self.0.lock() else { return };
        let state = &mut *guard;
        state.wide.clear();
        state
            .wide
            .extend(bytes.chunks_exact(2).map(|pair| f32::from(i16::from_le_bytes([pair[0], pair[1]])) / 32768.0));
        let samples: &[f32] = match &mut state.surround {
            Some((surround, spatial)) => {
                let frames = state.wide.len() / state.channels;
                state.stereo.resize(frames * 2, 0.0);
                surround.process(&state.wide, &mut state.stereo, spatial.load(Ordering::Relaxed));
                &state.stereo
            }
            None => &state.wide,
        };
        // Whole frames only (2 samples), so left and right never swap.
        let room = state.ring.slots() / 2 * 2;
        for &sample in samples.iter().take(room) {
            let _ = state.ring.push(sample);
        }
    }

    fn fill(&self, out: &mut [u8]) -> bool {
        out.fill(0);
        false
    }
}

/// What the engine made for a line input, on its way to Windows.
struct LinePort(Mutex<(ClockBuffer, Vec<f32>)>);

impl Port for LinePort {
    fn played(&self, _bytes: &[u8]) {}

    fn fill(&self, out: &mut [u8]) -> bool {
        let Ok(mut guard) = self.0.lock() else {
            out.fill(0);
            return false;
        };
        let (buffer, scratch) = &mut *guard;
        scratch.resize(out.len() / 2, 0.0);
        let got = buffer.read(scratch);
        for (bytes, sample) in out.chunks_exact_mut(2).zip(scratch.iter()) {
            let value = (sample.clamp(-1.0, 1.0) * 32767.0).round() as i16;
            bytes.copy_from_slice(&value.to_le_bytes());
        }
        got > 0
    }
}

/// Boom-Box Silent: everything played there is dropped.
struct SilentPort;

impl Port for SilentPort {
    fn played(&self, _bytes: &[u8]) {}

    fn fill(&self, out: &mut [u8]) -> bool {
        out.fill(0);
        true
    }
}

/// The engine's side of the running devices.
pub struct Devices {
    channels: Vec<ClockBuffer>,
    mic: Producer<f32>,
    stream: Producer<f32>,
    stop: Arc<AtomicBool>,
}

impl Devices {
    /// Start the server and attach the cards in the background. Quick: it
    /// only binds the port and starts threads. Progress goes to `status`.
    pub fn start(status: Arc<Mutex<String>>, spatial: Arc<AtomicBool>) -> Result<Self, String> {
        if attach::usbip_exe().is_none() {
            return Err("usbip-win2 is not installed".into());
        }
        let listener = TcpListener::bind(("127.0.0.1", SERVER_PORT))
            .map_err(|err| format!("could not start the device server: {err}"))?;

        let mut channels = Vec::new();
        let mut line_rings: Vec<Producer<f32>> = Vec::new();
        let mut cards = Vec::new();
        for spec in descriptors::boombox_cards() {
            let port: Arc<dyn Port> = match spec.flow {
                Flow::Speaker if spec.product == SILENT_DEVICE => Arc::new(SilentPort),
                Flow::Speaker => {
                    let (tx, rx) = RingBuffer::new(RING_SAMPLES);
                    channels.push(clock_buffer(rx, SPEAKER_CUSHION, SPEAKER_CUSHION_MAX));
                    Arc::new(SpeakerPort::new(tx, spec.channels(), Some(spatial.clone())))
                }
                Flow::Line => {
                    let (tx, rx) = RingBuffer::new(RING_SAMPLES);
                    line_rings.push(tx);
                    let buffer = clock_buffer(rx, LINE_CUSHION, LINE_CUSHION_MAX);
                    Arc::new(LinePort(Mutex::new((buffer, Vec::new()))))
                }
            };
            cards.push(Card::new(spec, port));
        }
        // boombox_cards() lists Game, Chat, Media, Aux, Silent, Mic, Stream.
        if channels.len() != 4 || line_rings.len() != 2 {
            return Err("unexpected device list".into());
        }
        let stream = line_rings.pop().expect("two lines");
        let mic = line_rings.pop().expect("two lines");

        let stop = Arc::new(AtomicBool::new(false));
        let cards = Arc::new(cards);
        {
            let stop = stop.clone();
            let cards = cards.clone();
            thread::Builder::new()
                .name("boombox-vdev-server".into())
                .spawn(move || {
                    if let Err(err) = usbip::serve_until(listener, cards, &stop) {
                        log::warn!("Boom-Box device server stopped: {err}");
                    }
                })
                .map_err(|err| err.to_string())?;
        }
        {
            let stop = stop.clone();
            let count = cards.len();
            thread::Builder::new()
                .name("boombox-vdev-attach".into())
                .spawn(move || attach_missing(count, &stop, &status))
                .map_err(|err| err.to_string())?;
        }
        log::info!("Boom-Box devices: server on 127.0.0.1:{SERVER_PORT}");
        Ok(Self { channels, mic, stream, stop })
    }

    /// Add what programs played into the channel speakers to `inputs`.
    pub fn add_channels(&mut self, inputs: &mut [Vec<f32>; 4], scratch: &mut Vec<f32>) {
        for (buffer, input) in self.channels.iter_mut().zip(inputs.iter_mut()) {
            scratch.resize(input.len(), 0.0);
            if buffer.read(scratch) == 0 {
                continue;
            }
            for (dst, sample) in input.iter_mut().zip(scratch.iter()) {
                if sample.is_finite() {
                    *dst += *sample;
                }
            }
        }
    }

    /// Hand the cleaned microphone and the stream mix to their line inputs.
    /// `None` sends silence, which keeps the line's clock steady.
    pub fn write_lines(&mut self, mic: Option<&[f32]>, stream: Option<&[f32]>, samples: usize) {
        push_or_silence(&mut self.mic, mic, samples);
        push_or_silence(&mut self.stream, stream, samples);
    }

    /// Stop serving and detach the cards (in the background).
    pub fn turn_off(self) {
        self.stop.store(true, Ordering::Relaxed);
        // Wake the server's accept() so it sees the stop.
        let _ = TcpStream::connect_timeout(&([127, 0, 0, 1], SERVER_PORT).into(), Duration::from_millis(200));
        let _ = thread::Builder::new()
            .name("boombox-vdev-detach".into())
            .spawn(|| attach::detach_all(SERVER_PORT));
        log::info!("Boom-Box devices turned off");
    }
}

fn push_or_silence(ring: &mut Producer<f32>, samples: Option<&[f32]>, count: usize) {
    // Whole frames only; when the ring is full the newest audio is dropped
    // and the ClockBuffer on the other side catches up.
    let room = ring.slots() / 2 * 2;
    match samples {
        Some(samples) => {
            for sample in samples.iter().take(room) {
                let _ = ring.push(if sample.is_finite() { *sample } else { 0.0 });
            }
        }
        None => {
            for _ in 0..count.min(room) {
                let _ = ring.push(0.0);
            }
        }
    }
}

/// Attach each card that is not attached yet. usbip-win2 reconnects cards
/// that were attached before, so after a restart there may be none to do.
fn attach_missing(count: usize, stop: &AtomicBool, status: &Mutex<String>) {
    let set = |text: String| {
        if let Ok(mut slot) = status.lock() {
            *slot = text;
        }
    };
    set("Adding the Boom-Box devices…".into());
    let attached: Vec<String> = attach::attached(SERVER_PORT).into_iter().map(|(_, bus)| bus).collect();
    let mut failed = Vec::new();
    for index in 0..count {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let bus = usbip::bus_id(index);
        if attached.contains(&bus) {
            continue;
        }
        if let Err(err) = attach::attach(SERVER_PORT, &bus) {
            log::warn!("could not attach Boom-Box device {bus}: {err}");
            failed.push(err);
        }
    }
    if failed.is_empty() {
        set(format!("{count} Boom-Box devices are on"));
    } else {
        set(format!("{} of {count} Boom-Box devices could not be added: {}", failed.len(), failed[0]));
    }
}

/// Detach our cards if any are attached (the setting is off). Blocking.
pub fn detach_leftovers() {
    if attach::usbip_exe().is_some() && !attach::attached(SERVER_PORT).is_empty() {
        attach::detach_all(SERVER_PORT);
        log::info!("detached Boom-Box devices left from an earlier run");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_speakers_are_recognised_by_name() {
        assert!(is_channel_speaker("Speakers (Boom-Box Chat)"));
        assert!(is_channel_speaker("Speakers (Boom-Box Game)"));
        assert!(!is_channel_speaker("Speakers (Boom-Box Silent)"));
        assert!(!is_channel_speaker("Headphones (A50 Game)"));
    }

    #[test]
    fn speaker_audio_reaches_the_ring_as_floats() {
        let (tx, mut rx) = RingBuffer::new(8);
        let port = SpeakerPort::stereo(tx);
        let mut bytes = Vec::new();
        for value in [16384i16, -16384, 0, 32767] {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        port.played(&bytes);
        let got: Vec<f32> = std::iter::from_fn(|| rx.pop().ok()).collect();
        assert_eq!(got, vec![0.5, -0.5, 0.0, 32767.0 / 32768.0]);
    }

    #[test]
    fn a_full_ring_keeps_whole_frames() {
        let (tx, mut rx) = RingBuffer::new(5);
        let port = SpeakerPort::stereo(tx);
        port.played(&[1u8; 16]); // 4 frames into room for 2.5
        let got: Vec<f32> = std::iter::from_fn(|| rx.pop().ok()).collect();
        assert_eq!(got.len(), 4);
    }
}

#[cfg(test)]
mod surround_tests {
    use super::*;

    #[test]
    fn game_7_1_arrives_as_stereo() {
        let (tx, mut rx) = RingBuffer::new(4_096);
        let flag = Arc::new(AtomicBool::new(false));
        let port = SpeakerPort::new(tx, 8, Some(flag));
        // 10 frames of 7.1 with only side left playing, folded down.
        let mut bytes = Vec::new();
        for _ in 0..10 {
            for channel in 0..8 {
                let value: i16 = if channel == 6 { 16384 } else { 0 };
                bytes.extend_from_slice(&value.to_le_bytes());
            }
        }
        port.played(&bytes);
        let got: Vec<f32> = std::iter::from_fn(|| rx.pop().ok()).collect();
        assert_eq!(got.len(), 20, "10 stereo frames");
        assert!((got[0] - 0.5 * 0.707).abs() < 1e-3 && got[1] == 0.0, "side left folds to the left: {:?}", &got[..2]);
    }
}