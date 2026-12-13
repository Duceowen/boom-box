//! A USB/IP server that offers one device: the pretend sound card.
//!
//! The USB/IP client (usbip-win2 on Windows) connects over TCP, lists or
//! imports the device, and then sends USB requests (URBs) as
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
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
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
pub const BUS_ID: &str = "1-1";
const BUS_NUM: u32 = 1;
const DEV_NUM: u32 = 2;
const SPEED_FULL: u32 = 2;
const EPIPE: i32 = -32;
const ECONNRESET: i32 = -104;
/// The loopback keeps at most this much audio (200 ms).
const LOOP_LIMIT: usize = desc::PACKET_BYTES * 200;

/// What the card does with audio, and counters for the stats line.
#[derive(Default)]
pub struct Card {
    /// Playback goes in here; the microphone reads it back out. A cable.
    loopback: Mutex<VecDeque<u8>>,
    pub played_packets: AtomicU64,
    pub recorded_packets: AtomicU64,
    pub short_packets: AtomicU64,
    /// Loudest played sample since the stats line last read it (0..32767).
    pub played_peak: AtomicU32,
    alternates: Mutex<[u8; 3]>,
}

impl Card {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn play(&self, bytes: &[u8]) {
        let mut peak = 0u32;
        for pair in bytes.chunks_exact(2) {
            peak = peak.max(i16::from_le_bytes([pair[0], pair[1]]).unsigned_abs() as u32);
        }
        self.played_peak.fetch_max(peak, Ordering::Relaxed);
        let mut buffer = self.loopback.lock().unwrap();
        buffer.extend(bytes);
        while buffer.len() > LOOP_LIMIT {
            buffer.pop_front();
        }
    }

    fn record(&self, out: &mut [u8]) {
        let mut buffer = self.loopback.lock().unwrap();
        let have = buffer.len().min(out.len());
        for (dst, src) in out.iter_mut().zip(buffer.drain(..have)) {
            *dst = src;
        }
        if have < out.len() {
            out[have..].fill(0);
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
                0x01 => trim(desc::device()),
                0x02 => trim(desc::configuration()),
                0x03 => desc::string(value as u8).map_or(Err(EPIPE), trim),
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
                alts.get(index as usize).map_or(Err(EPIPE), |alt| trim(vec![*alt]))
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

/// `struct usbip_usb_device`, 312 bytes.
pub fn device_record() -> Vec<u8> {
    let mut out = Vec::with_capacity(312);
    let mut path = format!("/sys/devices/boombox/{BUS_ID}").into_bytes();
    path.resize(256, 0);
    out.extend(path);
    let mut bus = BUS_ID.as_bytes().to_vec();
    bus.resize(32, 0);
    out.extend(bus);
    put_u32(&mut out, BUS_NUM);
    put_u32(&mut out, DEV_NUM);
    put_u32(&mut out, SPEED_FULL);
    put_u16(&mut out, desc::VENDOR_ID);
    put_u16(&mut out, desc::PRODUCT_ID);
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
    IsoOut { start_frame: u32, packets: Vec<IsoPacket> },
    /// Audio for the host; filled from the card when it is due.
    IsoIn { start_frame: u32, packets: Vec<IsoPacket> },
    Unlink(i32),
}

fn ret_submit(seqnum: u32, status: i32, start_frame: u32, data: &[u8], iso: Option<&[IsoPacket]>) -> Vec<u8> {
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

pub fn serve(listener: TcpListener, card: Arc<Card>) -> io::Result<()> {
    for stream in listener.incoming() {
        let stream = stream?;
        let card = card.clone();
        thread::spawn(move || {
            let peer = stream.peer_addr().ok();
            match handle(stream, card) {
                Ok(()) => eprintln!("usbip: {peer:?} closed"),
                Err(err) => eprintln!("usbip: {peer:?} ended: {err}"),
            }
        });
    }
    Ok(())
}

fn handle(mut stream: TcpStream, card: Arc<Card>) -> io::Result<()> {
    stream.set_nodelay(true)?;
    let _version = read_u16(&mut stream)?;
    let code = read_u16(&mut stream)?;
    let _status = read_u32(&mut stream)?;
    match code {
        OP_REQ_DEVLIST => {
            let mut out = op_header(OP_REP_DEVLIST, 0);
            put_u32(&mut out, 1);
            out.extend(device_record());
            // Each interface: class, subclass, protocol, padding.
            out.extend_from_slice(&[1, 1, 0, 0, 1, 2, 0, 0, 1, 2, 0, 0]);
            stream.write_all(&out)
        }
        OP_REQ_IMPORT => {
            let mut bus = [0u8; 32];
            stream.read_exact(&mut bus)?;
            let asked = String::from_utf8_lossy(&bus).trim_end_matches('\0').to_string();
            if asked != BUS_ID {
                return stream.write_all(&op_header(OP_REP_IMPORT, 1));
            }
            let mut out = op_header(OP_REP_IMPORT, 0);
            out.extend(device_record());
            stream.write_all(&out)?;
            eprintln!("usbip: device {BUS_ID} attached");
            urbs(stream, card)
        }
        other => Err(io::Error::new(io::ErrorKind::InvalidData, format!("unknown op {other:#06x}"))),
    }
}

struct Queue {
    jobs: Vec<Job>,
    closed: bool,
}

fn urbs(mut stream: TcpStream, card: Arc<Card>) -> io::Result<()> {
    let queue = Arc::new((Mutex::new(Queue { jobs: Vec::new(), closed: false }), Condvar::new()));
    let sender = {
        let queue = queue.clone();
        let card = card.clone();
        let out = stream.try_clone()?;
        thread::spawn(move || send_loop(out, &queue, &card))
    };
    // Per isochronous endpoint: when its last queued packet completes.
    let mut next_due: [Option<Instant>; 2] = [None, None];
    let epoch = Instant::now();
    let mut traced = [0u32; 2];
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
                                "t={} control {:02x?} out={:02x?} -> {}",
                                now.duration_since(epoch).as_millis(),
                                setup,
                                data,
                                match &answer { Ok(reply) => format!("ok {} bytes", reply.len()), Err(s) => format!("status {s}") }
                            );
                        }
                        kind = match answer {
                            Ok(reply) => JobKind::Control(0, reply),
                            Err(status) => JobKind::Control(status, Vec::new()),
                        };
                    } else if iso && (ep == 1 && direction == 0 || ep == 2 && direction == 1) {
                        if trace() && traced[(ep - 1) as usize] < 40 {
                            traced[(ep - 1) as usize] += 1;
                            let sizes: Vec<u32> = packets.iter().map(|p| p.length).collect();
                            eprintln!(
                                "t={} iso seq={seqnum} ep={ep} dir={direction} flags={:#x} start={} n={} len={length} sizes={sizes:?} due_ahead={:?}",
                                now.duration_since(epoch).as_millis(),
                                word(5),
                                word(7),
                                packets.len(),
                                next_due[(ep - 1) as usize].map(|t| t.saturating_duration_since(now).as_millis())
                            );
                        }
                        if trace() && next_due[(ep - 1) as usize].is_none() {
                            eprintln!("first iso urb ep={ep} dir={direction} packets={} len={length}", packets.len());
                        }
                        let slot = &mut next_due[(ep - 1) as usize];
                        // Carry on exactly where the last request ended, so
                        // the stream's frames are back to back. Only after a
                        // real stall (or on first use) restart from now.
                        let base = match *slot {
                            Some(t) if t + Duration::from_millis(50) > now => t,
                            _ => now,
                        };
                        due = base + Duration::from_millis(packets.len() as u64);
                        *slot = Some(due);
                        // USB frame numbers come from one bus clock (1 ms per
                        // frame), not a counter shared by the two streams.
                        let start_frame = (base.saturating_duration_since(epoch).as_millis() as u32).wrapping_add(1000);
                        if direction == 0 {
                            for p in &packets {
                                let start = p.offset as usize;
                                let end = (start + p.length as usize).min(data.len());
                                if start < end {
                                    card.play(&data[start..end]);
                                }
                            }
                            card.played_packets.fetch_add(packets.len() as u64, Ordering::Relaxed);
                            kind = JobKind::IsoOut { start_frame, packets };
                        } else {
                            kind = JobKind::IsoIn { start_frame, packets };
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
                    if trace() {
                        eprintln!("t={} unlink seq={target} -> {status}", epoch.elapsed().as_millis());
                    }
                    q.jobs.push(Job { due: Instant::now(), seqnum, kind: JobKind::Unlink(status) });
                    wake.notify_one();
                }
                other => {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, format!("unknown command {other}")));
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
    result
}

/// Set BOOMBOX_VDEV_TRACE=1 to print every control request.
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
                let soonest = q.jobs.iter().enumerate().min_by_key(|(_, job)| job.due).map(|(i, job)| (i, job.due));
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
            JobKind::IsoOut { start_frame, packets } => ret_submit(job.seqnum, 0, start_frame, &[], Some(&packets)),
            JobKind::IsoIn { start_frame, packets } => {
                // Packed: each packet's bytes back to back.
                let total: usize = packets.iter().map(|p| p.length as usize).sum();
                let mut data = vec![0u8; total];
                card.record(&mut data);
                card.recorded_packets.fetch_add(packets.len() as u64, Ordering::Relaxed);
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

    fn start() -> u16 {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let card = Card::new();
        thread::spawn(move || serve(listener, card));
        port
    }

    fn submit(seqnum: u32, direction: u32, ep: u32, length: u32, packets: u32, setup: [u8; 8]) -> Vec<u8> {
        let mut out = Vec::new();
        for v in [CMD_SUBMIT, seqnum, (BUS_NUM << 16) | DEV_NUM, direction, ep, 0, length, 0, packets, 1] {
            put_u32(&mut out, v);
        }
        out.extend_from_slice(&setup);
        out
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
    fn the_device_is_listed() {
        let mut stream = TcpStream::connect(("127.0.0.1", start())).unwrap();
        stream.write_all(&op_header(OP_REQ_DEVLIST, 0)).unwrap();
        let mut reply = Vec::new();
        stream.read_to_end(&mut reply).unwrap();
        assert_eq!(u16::from_be_bytes([reply[2], reply[3]]), OP_REP_DEVLIST);
        assert_eq!(u32::from_be_bytes(reply[8..12].try_into().unwrap()), 1);
        assert_eq!(reply.len(), 12 + 312 + 4 * desc::NUM_INTERFACES as usize);
        assert_eq!(&reply[12 + 256..12 + 259], BUS_ID.as_bytes());
    }

    #[test]
    fn played_audio_comes_back_out_of_the_microphone_in_real_time() {
        let mut stream = TcpStream::connect(("127.0.0.1", start())).unwrap();
        let mut import = op_header(OP_REQ_IMPORT, 0);
        let mut bus = BUS_ID.as_bytes().to_vec();
        bus.resize(32, 0);
        import.extend(bus);
        stream.write_all(&import).unwrap();
        let mut reply = [0u8; 8 + 312];
        stream.read_exact(&mut reply).unwrap();
        assert_eq!(u32::from_be_bytes(reply[4..8].try_into().unwrap()), 0, "import refused");

        // GET_DESCRIPTOR(device), 18 bytes.
        stream.write_all(&submit(1, 1, 0, 18, 0, [0x80, 0x06, 0, 1, 0, 0, 18, 0])).unwrap();
        let (seq, status, data, _) = read_ret(&mut stream, true);
        assert_eq!((seq, status), (1, 0));
        assert_eq!(data, desc::device());

        // A request the card does not know is stalled, not ignored.
        stream.write_all(&submit(2, 1, 0, 2, 0, [0xC0, 0x55, 0, 0, 0, 0, 2, 0])).unwrap();
        let (_, status, _, _) = read_ret(&mut stream, true);
        assert_eq!(status, EPIPE);

        // 8 ms of playback: 8 packets with a ramp in them.
        let n = 8u32;
        let size = desc::PACKET_BYTES as u32;
        let audio: Vec<u8> = (0..n * size).map(|i| (i % 251) as u8).collect();
        let started = Instant::now();
        let mut out = submit(3, 0, 1, n * size, n, [0; 8]);
        out.extend(&audio);
        for i in 0..n {
            for v in [i * size, size, 0, 0] {
                put_u32(&mut out, v);
            }
        }
        stream.write_all(&out).unwrap();
        let (seq, status, _, packets) = read_ret(&mut stream, false);
        assert_eq!((seq, status, packets), (3, 0, n));
        let took = started.elapsed();
        assert!(took >= Duration::from_millis(7), "completed too early: {took:?}");

        // Record the same 8 ms back.
        let mut ask = submit(4, 1, 2, n * size, n, [0; 8]);
        for i in 0..n {
            for v in [i * size, size, 0, 0] {
                put_u32(&mut ask, v);
            }
        }
        stream.write_all(&ask).unwrap();
        let (seq, status, data, packets) = read_ret(&mut stream, true);
        assert_eq!((seq, status, packets), (4, 0, n));
        assert_eq!(data, audio, "the microphone did not return what was played");
    }
}
