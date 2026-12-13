//! A USB/IP server that offers Boom-Box's pretend sound cards, one USB
//! device per Boom-Box device, on bus ids 1-1, 1-2 and so on.
//!
//! The USB/IP client (usbip-win2 on Windows) connects over TCP, lists or
//! imports a device, and then sends USB requests (URBs) as
//! `CMD_SUBMIT` messages. Each gets a `RET_SUBMIT` back. Control requests
//! are answered at once. Isochronous audio packets are completed on a
//! one-packet-per-millisecond clock, as a real USB bus would.
//!
//! All protocol integers are big-endian. USB descriptors and setup packets
//! inside are little-endian, as on a real bus.

use crate::descriptors as desc;
use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub const USBIP_VERSION: u16 = 0x0111;
pub const OP_REQ_DEVLIST: u16 = 0x8005;
pub const OP_REP_DEVLIST: u16 = 0x0005;
pub const OP_REQ_IMPORT: u16 = 0x8003;
pub const OP_REP_IMPORT: u16 = 0x0003;
pub const CMD_SUBMIT: u32 = 1;
pub const CMD_UNLINK: u32 = 2;
pub const RET_SUBMIT: u32 = 3;
pub const RET_UNLINK: u32 = 4;
const BUS_NUM: u32 = 1;
const SPEED_FULL: u32 = 2;
const EPIPE: i32 = -32;
const ECONNRESET: i32 = -104;
/// How long before a playback request's audio runs out it is completed.
const PLAYBACK_SLACK: Duration = Duration::from_millis(8);
/// A pipe keeps at most this much audio (200 ms); older audio is dropped.
const PIPE_LIMIT: usize = desc::PACKET_BYTES * 200;

/// The bus id of the card at `index` in the list: "1-1", "1-2", ...
pub fn bus_id(index: usize) -> String {
    format!("{BUS_NUM}-{}", index + 1)
}

/// Where a card's audio goes or comes from. Audio is 48 kHz 16-bit stereo,
/// little-endian, whole frames. Called on the server's threads, once per
/// USB request (about every 10 ms).
pub trait Port: Send + Sync {
    /// A speaker card: Windows played these bytes.
    fn played(&self, bytes: &[u8]);
    /// A line card: fill `out` with what Windows will record. Return false
    /// if there was not enough audio (the rest is silence).
    fn fill(&self, out: &mut [u8]) -> bool;
}

/// 16-bit stereo audio in flight between two cards (a test cable). A byte
/// FIFO that always holds whole frames, capped at 200 ms.
#[derive(Default)]
pub struct Pipe {
    buffer: Mutex<VecDeque<u8>>,
}

impl Pipe {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn push(&self, bytes: &[u8]) {
        let mut buffer = self.buffer.lock().unwrap();
        buffer.extend(bytes);
        let over = buffer.len().saturating_sub(PIPE_LIMIT);
        // Drop whole frames (4 bytes) so the channels never swap.
        let over = (over.div_ceil(4) * 4).min(buffer.len());
        buffer.drain(..over);
    }

    /// Fills `out`; returns false (and pads with silence) when short.
    pub fn pull(&self, out: &mut [u8]) -> bool {
        let mut buffer = self.buffer.lock().unwrap();
        let have = buffer.len().min(out.len());
        for (dst, src) in out.iter_mut().zip(buffer.drain(..have)) {
            *dst = src;
        }
        out[have..].fill(0);
        have == out.len()
    }
}

impl Port for Pipe {
    fn played(&self, bytes: &[u8]) {
        self.push(bytes);
    }
    fn fill(&self, out: &mut [u8]) -> bool {
        self.pull(out)
    }
}

/// One pretend sound card: its descriptors, its port, and counters.
pub struct Card {
    pub spec: desc::CardSpec,
    /// Speaker: what programs played goes here. Line: what programs
    /// record comes from here.
    pub port: Arc<dyn Port>,
    pub packets: AtomicU64,
    pub short_packets: AtomicU64,
    /// Loudest sample played into a speaker since last read (0..32767).
    pub peak: AtomicU32,
    /// The same per channel slot, for checking where Windows puts each channel.
    pub slot_peaks: [AtomicU32; 8],
    alternates: Mutex<[u8; desc::NUM_INTERFACES as usize]>,
}

impl Card {
    pub fn new(spec: desc::CardSpec, port: Arc<dyn Port>) -> Arc<Self> {
        Arc::new(Self {
            spec,
            port,
            packets: AtomicU64::new(0),
            short_packets: AtomicU64::new(0),
            peak: AtomicU32::new(0),
            slot_peaks: std::array::from_fn(|_| AtomicU32::new(0)),
            alternates: Mutex::new([0; desc::NUM_INTERFACES as usize]),
        })
    }

    fn play(&self, bytes: &[u8]) {
        let channels = self.spec.channels().max(1);
        let mut peak = 0u32;
        let mut slots = [0u32; 8];
        for (index, pair) in bytes.chunks_exact(2).enumerate() {
            let level = i16::from_le_bytes([pair[0], pair[1]]).unsigned_abs() as u32;
            peak = peak.max(level);
            let slot = (index % channels).min(7);
            slots[slot] = slots[slot].max(level);
        }
        self.peak.fetch_max(peak, Ordering::Relaxed);
        for (store, level) in self.slot_peaks.iter().zip(slots) {
            store.fetch_max(level, Ordering::Relaxed);
        }
        self.port.played(bytes);
    }

    fn record(&self, out: &mut [u8]) {
        if !self.port.fill(out) {
            self.short_packets.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Answer a control request. `Ok` is the data for an IN request (empty
    /// for OUT), `Err` a USB status such as a stall.
    pub fn control(&self, setup: [u8; 8], _out_data: &[u8]) -> Result<Vec<u8>, i32> {
        let request_type = setup[0];
        let request = setup[1];
        let value = u16::from_le_bytes([setup[2], setup[3]]);
        let index = u16::from_le_bytes([setup[4], setup[5]]);
        let length = u16::from_le_bytes([setup[6], setup[7]]) as usize;
        let trim = |mut data: Vec<u8>| {
            data.truncate(length);
            Ok(data)
        };
        match (request_type, request) {
            // GET_STATUS
            (0x80 | 0x81 | 0x82, 0x00) => trim(vec![0, 0]),
            // GET_DESCRIPTOR
            (0x80, 0x06) => match (value >> 8) as u8 {
                0x01 => trim(self.spec.device()),
                0x02 => trim(self.spec.configuration()),
                0x03 => self.spec.string(value as u8).map_or(Err(EPIPE), trim),
                // Device qualifier and the rest: a full-speed-only device stalls.
                _ => Err(EPIPE),
            },
            // GET_CONFIGURATION
            (0x80, 0x08) => trim(vec![1]),
            // SET_CONFIGURATION
            (0x00, 0x09) => Ok(Vec::new()),
            // GET_INTERFACE
            (0x81, 0x0A) => {
                let alts = self.alternates.lock().unwrap();
                alts.get(index as usize)
                    .map_or(Err(EPIPE), |alt| trim(vec![*alt]))
            }
            // SET_INTERFACE
            (0x01, 0x0B) => {
                let mut alts = self.alternates.lock().unwrap();
                match alts.get_mut(index as usize) {
                    Some(slot) if value <= 1 => {
                        *slot = value as u8;
                        Ok(Vec::new())
                    }
                    _ => Err(EPIPE),
                }
            }
            // CLEAR_FEATURE / SET_FEATURE on an endpoint (halt): nothing to do.
            (0x02, 0x01 | 0x03) => Ok(Vec::new()),
            // Audio class, endpoint: SET_CUR / GET_CUR sampling frequency.
            (0x22, 0x01) => Ok(Vec::new()),
            (0xA2, 0x81 | 0x82 | 0x83 | 0x84) => {
                let rate = desc::SAMPLE_RATE.to_le_bytes();
                trim(vec![rate[0], rate[1], rate[2]])
            }
            _ => Err(EPIPE),
        }
    }
}

// ---------------------------------------------------------------- wire format

fn read_u16(stream: &mut impl Read) -> io::Result<u16> {
    let mut b = [0; 2];
    stream.read_exact(&mut b)?;
    Ok(u16::from_be_bytes(b))
}

fn read_u32(stream: &mut impl Read) -> io::Result<u32> {
    let mut b = [0; 4];
    stream.read_exact(&mut b)?;
    Ok(u32::from_be_bytes(b))
}

fn put_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_be_bytes());
}

fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_be_bytes());
}

/// `struct usbip_usb_device`, 312 bytes, for the card at `index`.
pub fn device_record(card: &Card, index: usize) -> Vec<u8> {
    let bus_id = bus_id(index);
    let mut out = Vec::with_capacity(312);
    let mut path = format!("/sys/devices/boombox/{bus_id}").into_bytes();
    path.resize(256, 0);
    out.extend(path);
    let mut bus = bus_id.into_bytes();
    bus.resize(32, 0);
    out.extend(bus);
    put_u32(&mut out, BUS_NUM);
    put_u32(&mut out, index as u32 + 2); // device number
    put_u32(&mut out, SPEED_FULL);
    put_u16(&mut out, desc::VENDOR_ID);
    put_u16(&mut out, card.spec.product_id);
    put_u16(&mut out, desc::BCD_DEVICE);
    out.extend_from_slice(&[0, 0, 0, 1, 1, desc::NUM_INTERFACES]);
    out
}

fn op_header(code: u16, status: u32) -> Vec<u8> {
    let mut out = Vec::new();
    put_u16(&mut out, USBIP_VERSION);
    put_u16(&mut out, code);
    put_u32(&mut out, status);
    out
}

#[derive(Clone, Copy, Debug)]
struct IsoPacket {
    offset: u32,
    length: u32,
}

/// One reply waiting for its time.
struct Job {
    due: Instant,
    seqnum: u32,
    kind: JobKind,
}

enum JobKind {
    /// Control reply: status and IN data, sent at once.
    Control(i32, Vec<u8>),
    /// Audio from the host, already played; complete it on time.
    IsoOut {
        start_frame: u32,
        packets: Vec<IsoPacket>,
    },
    /// Audio for the host; filled from the card when it is due.
    IsoIn {
        start_frame: u32,
        packets: Vec<IsoPacket>,
    },
    Unlink(i32),
}

fn ret_submit(
    seqnum: u32,
    status: i32,
    start_frame: u32,
    data: &[u8],
    iso: Option<&[IsoPacket]>,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(48 + data.len());
    put_u32(&mut out, RET_SUBMIT);
    put_u32(&mut out, seqnum);
    put_u32(&mut out, 0); // devid
    put_u32(&mut out, 0); // direction
    put_u32(&mut out, 0); // ep
    put_u32(&mut out, status as u32);
    let actual: u32 = match iso {
        Some(packets) => packets.iter().map(|p| p.length).sum(),
        None => data.len() as u32,
    };
    put_u32(&mut out, actual);
    put_u32(&mut out, start_frame);
    put_u32(&mut out, iso.map_or(0, |p| p.len() as u32));
    put_u32(&mut out, 0); // error count
    out.extend_from_slice(&[0; 8]);
    out.extend_from_slice(data);
    if let Some(packets) = iso {
        for p in packets {
            put_u32(&mut out, p.offset);
            put_u32(&mut out, p.length);
            put_u32(&mut out, p.length); // actual length: every packet full
            put_u32(&mut out, 0);
        }
    }
    out
}

fn ret_unlink(seqnum: u32, status: i32) -> Vec<u8> {
    let mut out = Vec::with_capacity(48);
    put_u32(&mut out, RET_UNLINK);
    put_u32(&mut out, seqnum);
    out.extend_from_slice(&[0; 12]);
    put_u32(&mut out, status as u32);
    out.extend_from_slice(&[0; 24]);
    out
}

// ---------------------------------------------------------------- the server

/// Each interface's class, subclass, protocol and padding, as listed.
const INTERFACE_LIST: [u8; 8] = [1, 1, 0, 0, 1, 2, 0, 0];

pub fn serve(listener: TcpListener, cards: Arc<Vec<Arc<Card>>>) -> io::Result<()> {
    serve_until(listener, cards, &AtomicBool::new(false))
}

/// Serve until `stop` is set. The accept loop only notices `stop` when the
/// next connection arrives, so whoever sets it should then connect once.
/// Cards already attached keep running until usbip detaches them.
pub fn serve_until(
    listener: TcpListener,
    cards: Arc<Vec<Arc<Card>>>,
    stop: &AtomicBool,
) -> io::Result<()> {
    for stream in listener.incoming() {
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        let stream = stream?;
        let cards = cards.clone();
        thread::spawn(move || {
            let peer = stream.peer_addr().ok();
            match handle(stream, &cards) {
                Ok(()) => {}
                Err(err) => eprintln!("usbip: {peer:?} ended: {err}"),
            }
        });
    }
    Ok(())
}

fn handle(mut stream: TcpStream, cards: &[Arc<Card>]) -> io::Result<()> {
    stream.set_nodelay(true)?;
    let _version = read_u16(&mut stream)?;
    let code = read_u16(&mut stream)?;
    let _status = read_u32(&mut stream)?;
    match code {
        OP_REQ_DEVLIST => {
            let mut out = op_header(OP_REP_DEVLIST, 0);
            put_u32(&mut out, cards.len() as u32);
            for (index, card) in cards.iter().enumerate() {
                out.extend(device_record(card, index));
                out.extend_from_slice(&INTERFACE_LIST);
            }
            stream.write_all(&out)
        }
        OP_REQ_IMPORT => {
            let mut bus = [0u8; 32];
            stream.read_exact(&mut bus)?;
            let asked = String::from_utf8_lossy(&bus)
                .trim_end_matches('\0')
                .to_string();
            let Some(index) = (0..cards.len()).find(|&i| bus_id(i) == asked) else {
                return stream.write_all(&op_header(OP_REP_IMPORT, 1));
            };
            let card = cards[index].clone();
            let mut out = op_header(OP_REP_IMPORT, 0);
            out.extend(device_record(&card, index));
            stream.write_all(&out)?;
            eprintln!("usbip: {asked} ({}) attached", card.spec.product);
            let result = urbs(stream, card.clone());
            eprintln!("usbip: {asked} ({}) detached", card.spec.product);
            result
        }
        other => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unknown op {other:#06x}"),
        )),
    }
}

struct Queue {
    jobs: Vec<Job>,
    closed: bool,
}

fn urbs(mut stream: TcpStream, card: Arc<Card>) -> io::Result<()> {
    let queue = Arc::new((
        Mutex::new(Queue {
            jobs: Vec::new(),
            closed: false,
        }),
        Condvar::new(),
    ));
    let sender = {
        let queue = queue.clone();
        let card = card.clone();
        let out = stream.try_clone()?;
        thread::spawn(move || send_loop(out, &queue, &card))
    };
    // USB/IP gives the endpoint number without its direction bit.
    let speaker = card.spec.flow == desc::Flow::Speaker;
    let stream_ep = u32::from(card.spec.flow.endpoint() & 0x0F);
    let stream_dir = if speaker { 0 } else { 1 };
    // When the audio queued so far ends, on the bus clock.
    let mut audio_end: Option<Instant> = None;
    // USB frame number for the next request: back to back from 0.
    let mut frame = 0u32;
    let epoch = Instant::now();
    let mut traced = 0u32;
    let result = (|| -> io::Result<()> {
        loop {
            let mut header = [0u8; 48];
            stream.read_exact(&mut header)?;
            let word = |i: usize| u32::from_be_bytes(header[i * 4..i * 4 + 4].try_into().unwrap());
            let (command, seqnum, direction, ep) = (word(0), word(1), word(3), word(4));
            match command {
                CMD_SUBMIT => {
                    let length = word(6) as usize;
                    let packets_n = word(8);
                    let setup: [u8; 8] = header[40..48].try_into().unwrap();
                    let mut data = vec![0u8; if direction == 0 { length } else { 0 }];
                    stream.read_exact(&mut data)?;
                    let iso = packets_n != 0 && packets_n != u32::MAX;
                    let mut packets = Vec::new();
                    if iso {
                        for _ in 0..packets_n {
                            let offset = read_u32(&mut stream)?;
                            let length = read_u32(&mut stream)?;
                            let _actual = read_u32(&mut stream)?;
                            let _status = read_u32(&mut stream)?;
                            packets.push(IsoPacket { offset, length });
                        }
                    }
                    let now = Instant::now();
                    let kind;
                    let mut due = now;
                    if ep == 0 {
                        let answer = card.control(setup, &data);
                        if trace() {
                            eprintln!(
                                "{} t={} control {:02x?} out={:02x?} -> {}",
                                card.spec.product,
                                now.duration_since(epoch).as_millis(),
                                setup,
                                data,
                                match &answer {
                                    Ok(reply) => format!("ok {} bytes", reply.len()),
                                    Err(s) => format!("status {s}"),
                                }
                            );
                        }
                        kind = match answer {
                            Ok(reply) => JobKind::Control(0, reply),
                            Err(status) => JobKind::Control(status, Vec::new()),
                        };
                    } else if iso && ep == stream_ep && direction == stream_dir {
                        if trace() && traced < 20 {
                            traced += 1;
                            eprintln!(
                                "{} t={} iso seq={seqnum} n={} len={length}",
                                card.spec.product,
                                now.duration_since(epoch).as_millis(),
                                packets.len()
                            );
                        }
                        // A request that arrives in time carries on back to
                        // back; one that arrives late starts now, as on a
                        // real bus.
                        let base = audio_end.map_or(now, |t| t.max(now));
                        let end = base + Duration::from_millis(packets.len() as u64);
                        audio_end = Some(end);
                        // Recording completes when its audio has been
                        // "captured". Playback completes a little before its
                        // audio runs out, so Windows (which keeps only one or
                        // two playback requests in flight) has the next one
                        // here in time.
                        due = if speaker {
                            end.checked_sub(PLAYBACK_SLACK).unwrap_or(now).max(now)
                        } else {
                            end
                        };
                        let start_frame = frame;
                        frame = frame.wrapping_add(packets.len() as u32);
                        if speaker {
                            for p in &packets {
                                let start = p.offset as usize;
                                let stop = (start + p.length as usize).min(data.len());
                                if start < stop {
                                    card.play(&data[start..stop]);
                                }
                            }
                            card.packets
                                .fetch_add(packets.len() as u64, Ordering::Relaxed);
                            kind = JobKind::IsoOut {
                                start_frame,
                                packets,
                            };
                        } else {
                            kind = JobKind::IsoIn {
                                start_frame,
                                packets,
                            };
                        }
                    } else {
                        kind = JobKind::Control(EPIPE, Vec::new());
                    }
                    push(&queue, Job { due, seqnum, kind });
                }
                CMD_UNLINK => {
                    let target = word(5);
                    let (lock, wake) = &*queue;
                    let mut q = lock.lock().unwrap();
                    let before = q.jobs.len();
                    q.jobs.retain(|job| job.seqnum != target);
                    let status = if q.jobs.len() < before { ECONNRESET } else { 0 };
                    q.jobs.push(Job {
                        due: Instant::now(),
                        seqnum,
                        kind: JobKind::Unlink(status),
                    });
                    wake.notify_one();
                }
                other => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("unknown command {other}"),
                    ));
                }
            }
        }
    })();
    {
        let (lock, wake) = &*queue;
        lock.lock().unwrap().closed = true;
        wake.notify_one();
    }
    let _ = sender.join();
    // A closed connection is how a detach looks from here.
    match result {
        Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => Ok(()),
        other => other,
    }
}

/// Set BOOMBOX_VDEV_TRACE=1 to print control requests and the first
/// audio requests of each card.
fn trace() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("BOOMBOX_VDEV_TRACE").is_some())
}

fn push(queue: &(Mutex<Queue>, Condvar), job: Job) {
    let (lock, wake) = queue;
    lock.lock().unwrap().jobs.push(job);
    wake.notify_one();
}

fn send_loop(mut out: TcpStream, queue: &(Mutex<Queue>, Condvar), card: &Card) {
    let (lock, wake) = queue;
    loop {
        let job = {
            let mut q = lock.lock().unwrap();
            loop {
                if q.closed {
                    return;
                }
                let now = Instant::now();
                let soonest = q
                    .jobs
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, job)| job.due)
                    .map(|(i, job)| (i, job.due));
                match soonest {
                    Some((i, due)) if due <= now => break q.jobs.swap_remove(i),
                    Some((_, due)) => q = wake.wait_timeout(q, due - now).unwrap().0,
                    None => q = wake.wait(q).unwrap(),
                }
            }
        };
        let bytes = match job.kind {
            JobKind::Control(status, data) => ret_submit(job.seqnum, status, 0, &data, None),
            JobKind::Unlink(status) => ret_unlink(job.seqnum, status),
            JobKind::IsoOut {
                start_frame,
                packets,
            } => ret_submit(job.seqnum, 0, start_frame, &[], Some(&packets)),
            JobKind::IsoIn {
                start_frame,
                packets,
            } => {
                // Packed: each packet's bytes back to back.
                let total: usize = packets.iter().map(|p| p.length as usize).sum();
                let mut data = vec![0u8; total];
                card.record(&mut data);
                card.packets
                    .fetch_add(packets.len() as u64, Ordering::Relaxed);
                ret_submit(job.seqnum, 0, start_frame, &data, Some(&packets))
            }
        };
        if out.write_all(&bytes).is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// All seven cards, with Game played into Mic like a cable.
    fn start() -> (u16, Vec<desc::CardSpec>) {
        let specs = desc::boombox_cards();
        let cable = Pipe::new();
        let cards: Vec<Arc<Card>> = specs
            .iter()
            .map(|spec| {
                let pipe = if spec.product.ends_with("Game") || spec.product.ends_with("Mic") {
                    cable.clone()
                } else {
                    Pipe::new()
                };
                Card::new(spec.clone(), pipe)
            })
            .collect();
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || serve(listener, Arc::new(cards)));
        (port, specs)
    }

    fn index_of(specs: &[desc::CardSpec], suffix: &str) -> usize {
        specs
            .iter()
            .position(|s| s.product.ends_with(suffix))
            .unwrap()
    }

    fn import(port: u16, index: usize) -> TcpStream {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let mut ask = op_header(OP_REQ_IMPORT, 0);
        let mut bus = bus_id(index).into_bytes();
        bus.resize(32, 0);
        ask.extend(bus);
        stream.write_all(&ask).unwrap();
        let mut reply = [0u8; 8 + 312];
        stream.read_exact(&mut reply).unwrap();
        assert_eq!(
            u32::from_be_bytes(reply[4..8].try_into().unwrap()),
            0,
            "import refused"
        );
        stream
    }

    fn submit(
        seqnum: u32,
        direction: u32,
        ep: u32,
        length: u32,
        packets: u32,
        setup: [u8; 8],
    ) -> Vec<u8> {
        let mut out = Vec::new();
        for v in [
            CMD_SUBMIT,
            seqnum,
            BUS_NUM << 16,
            direction,
            ep,
            0,
            length,
            0,
            packets,
            1,
        ] {
            put_u32(&mut out, v);
        }
        out.extend_from_slice(&setup);
        out
    }

    fn packet_list(out: &mut Vec<u8>, n: u32) {
        let size = desc::PACKET_BYTES as u32;
        for i in 0..n {
            for v in [i * size, size, 0, 0] {
                put_u32(out, v);
            }
        }
    }

    /// Reads a RET_SUBMIT; returns (seqnum, status, data, packet count).
    fn read_ret(stream: &mut TcpStream, direction_in: bool) -> (u32, i32, Vec<u8>, u32) {
        let mut header = [0u8; 48];
        stream.read_exact(&mut header).unwrap();
        let word = |i: usize| u32::from_be_bytes(header[i * 4..i * 4 + 4].try_into().unwrap());
        assert_eq!(word(0), RET_SUBMIT);
        let (seqnum, status, actual, packets) = (word(1), word(5) as i32, word(6), word(8));
        let mut data = vec![0; if direction_in { actual as usize } else { 0 }];
        stream.read_exact(&mut data).unwrap();
        let mut iso = vec![0; packets as usize * 16];
        stream.read_exact(&mut iso).unwrap();
        (seqnum, status, data, packets)
    }

    #[test]
    fn every_card_is_listed_on_its_own_bus_id() {
        let (port, specs) = start();
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.write_all(&op_header(OP_REQ_DEVLIST, 0)).unwrap();
        let mut reply = Vec::new();
        stream.read_to_end(&mut reply).unwrap();
        assert_eq!(u16::from_be_bytes([reply[2], reply[3]]), OP_REP_DEVLIST);
        assert_eq!(
            u32::from_be_bytes(reply[8..12].try_into().unwrap()) as usize,
            specs.len()
        );
        let record = 312 + INTERFACE_LIST.len();
        assert_eq!(reply.len(), 12 + specs.len() * record);
        for (i, spec) in specs.iter().enumerate() {
            let at = 12 + i * record;
            let bus = &reply[at + 256..at + 288];
            assert_eq!(
                String::from_utf8_lossy(bus).trim_end_matches('\0'),
                bus_id(i)
            );
            assert_eq!(
                u16::from_be_bytes([reply[at + 302], reply[at + 303]]),
                spec.product_id
            );
        }
    }

    #[test]
    fn each_card_answers_with_its_own_name() {
        let (port, specs) = start();
        let chat = index_of(&specs, "Chat");
        let mut stream = import(port, chat);
        // GET_DESCRIPTOR(string 2), up to 255 bytes.
        stream
            .write_all(&submit(
                1,
                1,
                0,
                255,
                0,
                [0x80, 0x06, 2, 3, 0x09, 0x04, 255, 0],
            ))
            .unwrap();
        let (_, status, data, _) = read_ret(&mut stream, true);
        assert_eq!(status, 0);
        assert_eq!(data, specs[chat].string(2).unwrap());
        // A request the card does not know is stalled, not ignored.
        stream
            .write_all(&submit(2, 1, 0, 2, 0, [0xC0, 0x55, 0, 0, 0, 0, 2, 0]))
            .unwrap();
        assert_eq!(read_ret(&mut stream, true).1, EPIPE);
        // A speaker has no recording endpoint.
        let mut ask = submit(3, 1, 1, 192, 1, [0; 8]);
        packet_list(&mut ask, 1);
        stream.write_all(&ask).unwrap();
        assert_eq!(read_ret(&mut stream, true).1, EPIPE);
    }

    #[test]
    fn what_plays_into_game_comes_out_of_mic_in_real_time() {
        let (port, specs) = start();
        let mut game = import(port, index_of(&specs, "Game"));
        let mut mic = import(port, index_of(&specs, "Mic"));

        let n = 8u32;
        let size = desc::PACKET_BYTES as u32;
        let audio: Vec<u8> = (0..n * size).map(|i| (i % 251) as u8).collect();
        // Three requests in a row, each sent once the last completes, as
        // Windows does: they still take real time (24 ms less the slack).
        let started = Instant::now();
        for round in 0..3u32 {
            let mut out = submit(1 + round, 0, 1, n * size, n, [0; 8]);
            out.extend(&audio);
            packet_list(&mut out, n);
            game.write_all(&out).unwrap();
            let (seq, status, _, packets) = read_ret(&mut game, false);
            assert_eq!((seq, status, packets), (1 + round, 0, n));
        }
        let took = started.elapsed();
        let floor = Duration::from_millis(3 * n as u64) - PLAYBACK_SLACK - Duration::from_millis(1);
        assert!(
            took >= floor,
            "playback ran faster than real time: {took:?}"
        );

        // The Mic card's endpoint 1 IN returns the first 8 ms.
        let mut ask = submit(9, 1, 1, n * size, n, [0; 8]);
        packet_list(&mut ask, n);
        mic.write_all(&ask).unwrap();
        let (seq, status, data, packets) = read_ret(&mut mic, true);
        assert_eq!((seq, status, packets), (9, 0, n));
        assert_eq!(data, audio, "Mic did not return what Game played");
    }

    #[test]
    fn a_full_pipe_drops_whole_frames() {
        let pipe = Pipe::new();
        pipe.push(&vec![1u8; PIPE_LIMIT]);
        pipe.push(&[2, 2, 2, 2, 3, 3]); // a frame and a half
        let mut out = vec![0u8; PIPE_LIMIT + 8];
        assert!(!pipe.pull(&mut out), "should come up short");
        // 6 bytes over: two whole frames (8 bytes) dropped from the front.
        let kept = PIPE_LIMIT - 2;
        assert_eq!(&out[kept - 6..kept], &[2, 2, 2, 2, 3, 3]);
    }
}
