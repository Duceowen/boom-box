//! Does a program's 7.1 audio reach Boom-Box as 8 separate channels?
//!
//! `surround_probe <playback device name part>` starts a copy of itself that
//! plays a different tone on each of the 8 channels of a 7.1 stream to that
//! device, then records that copy with per-process loopback asking for 7.1,
//! and prints how much of each tone landed in each captured channel. A strong
//! diagonal means the channels arrive separately; tones smeared across the
//! front pair mean Windows folded the surround down first.
//!
//! `surround_probe play <device name part>` is the player on its own.

#[cfg(windows)]
fn main() {
    probe::main();
}

#[cfg(not(windows))]
fn main() {
    eprintln!("surround_probe runs on Windows only");
}

#[cfg(windows)]
mod probe {
    use std::time::{Duration, Instant};
    use wasapi::{AudioClient, DeviceEnumerator, Direction, SampleType, StreamMode, WaveFormat};

    const RATE: u32 = 48_000;
    const CHANNELS: usize = 8;
    /// KSAUDIO_SPEAKER_7POINT1_SURROUND: FL FR FC LFE BL BR SL SR.
    const MASK_7_1: u32 = 0x63F;
    const NAMES: [&str; CHANNELS] = ["FL", "FR", "FC", "LFE", "BL", "BR", "SL", "SR"];
    /// One tone per channel. LFE gets a low one, as a game would send.
    const TONES: [f32; CHANNELS] = [500.0, 700.0, 900.0, 60.0, 1100.0, 1300.0, 1500.0, 1700.0];

    pub fn main() {
        let args: Vec<String> = std::env::args().skip(1).collect();
        match args.as_slice() {
            [mode, device] if mode == "play" => play(device, Duration::from_secs(8)),
            [mode] if mode == "formats" => formats(),
            [mode] if mode == "effects" => effects(),
            [mode] if mode == "clocks" => clocks(),
            [mode] if mode == "periods" => periods(),
            [mode, pid, secs, file] if mode == "record" => {
                record(pid.parse().expect("a process id"), secs.parse().expect("seconds"), file)
            }
            [mode, device, secs, file] if mode == "mic" => {
                mic(device, secs.parse().expect("seconds"), file)
            }
            [mode, pid] if mode == "timing" => timing(pid.parse().expect("a process id")),
            [device] => run(device),
            _ => eprintln!("usage: surround_probe <playback device name part>"),
        }
    }

    fn find_device(part: &str) -> wasapi::Device {
        let enumerator = DeviceEnumerator::new().expect("device enumerator");
        let collection = enumerator.get_device_collection(Direction::Render).expect("devices");
        let count = collection.get_nbr_devices().expect("device count");
        let wanted = part.to_lowercase();
        for index in 0..count {
            let device = collection.get_device_at_index(index).expect("device");
            let name = device.get_friendlyname().unwrap_or_default();
            if name.to_lowercase().contains(&wanted) {
                return device;
            }
        }
        panic!("no playback device whose name contains {part:?}");
    }

    fn play(part: &str, length: Duration) {
        let _ = wasapi::initialize_mta();
        let device = find_device(part);
        let mut client = device.get_iaudioclient().expect("audio client");
        if let Ok(mix) = client.get_mixformat() {
            eprintln!(
                "player: {} shares at {} ch",
                device.get_friendlyname().unwrap_or_default(),
                mix.get_nchannels()
            );
        }
        let format = WaveFormat::new(32, 32, SampleType::Float, RATE as usize, CHANNELS, Some(MASK_7_1));
        let mode = StreamMode::EventsShared { autoconvert: true, buffer_duration_hns: 200_000 };
        client.initialize_client(&format, Direction::Render, mode, None).expect("7.1 render stream");
        let event = client.set_get_eventhandle().expect("event");
        let render = client.get_audiorenderclient().expect("render client");
        client.start_stream().expect("start");
        let started = Instant::now();
        let mut n: u64 = 0;
        let mut bytes = Vec::new();
        while started.elapsed() < length {
            let frames = client.get_available_space_in_frames().unwrap_or(0) as usize;
            if frames > 0 {
                bytes.clear();
                for _ in 0..frames {
                    let t = n as f32 / RATE as f32;
                    for tone in TONES {
                        let sample = 0.2 * (std::f32::consts::TAU * tone * t).sin();
                        bytes.extend_from_slice(&sample.to_le_bytes());
                    }
                    n += 1;
                }
                render.write_to_device(&bytes, None).expect("write");
            }
            let _ = event.wait_for_event(100);
        }
        let _ = client.stop_stream();
    }

    /// For each playback device: its shared channel count, and whether its
    /// driver says it can take 7.1 (asked in exclusive mode; nothing is opened).
    /// Which voice effects Windows runs on each microphone, opened the normal
    /// way and raw. Records nothing.
    fn effects() {
        let _ = wasapi::initialize_mta();
        let list = DeviceEnumerator::new().unwrap().get_device_collection(Direction::Capture).unwrap();
        for device in list.into_iter() {
            let device = device.unwrap();
            println!("{}", device.get_friendlyname().unwrap_or_default());
            for (name, category, raw) in [
                ("normal", wasapi::StreamCategory::Other, false),
                ("call", wasapi::StreamCategory::Communications, false),
                ("raw", wasapi::StreamCategory::Other, true),
            ] {
                let result = (|| -> Result<String, String> {
                    let mut client = device.get_iaudioclient().map_err(|e| e.to_string())?;
                    let mut props = wasapi::AudioClientProperties::new().set_category(category);
                    if raw {
                        props = props.set_option(wasapi::StreamOption::Raw);
                    }
                    client.set_properties(props).map_err(|e| e.to_string())?;
                    let format = WaveFormat::new(32, 32, SampleType::Float, 48_000, 2, None);
                    let mode = StreamMode::EventsShared { autoconvert: true, buffer_duration_hns: 200_000 };
                    client.initialize_client(&format, Direction::Capture, mode, None).map_err(|e| e.to_string())?;
                    let found = client
                        .get_audio_effects_manager()
                        .and_then(|manager| manager.get_audio_effects())
                        .map_err(|e| e.to_string())?
                        .unwrap_or_default();
                    Ok(found.iter().map(|e| format!("{:?} on={}", e.id, e.state.0)).collect::<Vec<_>>().join(", "))
                })();
                println!("  {name:7} {result:?}");
            }
        }
    }

    fn formats() {
        let _ = wasapi::initialize_mta();
        let enumerator = DeviceEnumerator::new().expect("device enumerator");
        let collection = enumerator.get_device_collection(Direction::Render).expect("devices");
        for index in 0..collection.get_nbr_devices().expect("device count") {
            let Ok(device) = collection.get_device_at_index(index) else { continue };
            let name = device.get_friendlyname().unwrap_or_default();
            let Ok(client) = device.get_iaudioclient() else {
                println!("{name:<55} could not ask");
                continue;
            };
            let shared = client.get_mixformat().map(|f| f.get_nchannels()).unwrap_or(0);
            let mut seven = Vec::new();
            for bits in [32, 24, 16] {
                let kind = if bits == 32 { SampleType::Float } else { SampleType::Int };
                let storage = if bits == 24 { 32 } else { bits };
                let format = WaveFormat::new(storage, bits, kind, RATE as usize, CHANNELS, Some(MASK_7_1));
                let answer = client.is_supported(&format, wasapi::ShareMode::Exclusive);
                seven.push(format!("{bits}bit:{}", if answer.is_ok() { "yes" } else { "no" }));
            }
            println!("{name:<55} shared {shared} ch   7.1 exclusive {}", seven.join(" "));
        }
    }

    /// `surround_probe record <pid> <seconds> <file.wav>`: save what a program
    /// plays (stereo float, 48 kHz) so it can be checked for clicks.
    fn record(pid: u32, seconds: u64, file: &str) {
        let _ = wasapi::initialize_mta();
        let client = AudioClient::new_application_loopback_client(pid, true).expect("process loopback");
        save_capture(client, seconds, file);
    }

    /// `surround_probe mic <recording device name part> <seconds> <file.wav>`:
    /// save what a recording device hears, untouched (shared mode).
    fn mic(part: &str, seconds: u64, file: &str) {
        let _ = wasapi::initialize_mta();
        let enumerator = DeviceEnumerator::new().expect("device enumerator");
        let collection = enumerator.get_device_collection(Direction::Capture).expect("devices");
        let wanted = part.to_lowercase();
        let device = (0..collection.get_nbr_devices().expect("device count"))
            .filter_map(|index| collection.get_device_at_index(index).ok())
            .find(|device| device.get_friendlyname().unwrap_or_default().to_lowercase().contains(&wanted))
            .unwrap_or_else(|| panic!("no recording device whose name contains {part:?}"));
        eprintln!("recording {}", device.get_friendlyname().unwrap_or_default());
        save_capture(device.get_iaudioclient().expect("audio client"), seconds, file);
    }

    fn save_capture(mut client: AudioClient, seconds: u64, file: &str) {
        let format = WaveFormat::new(32, 32, SampleType::Float, RATE as usize, 2, None);
        let mode = StreamMode::EventsShared { autoconvert: true, buffer_duration_hns: 200_000 };
        client.initialize_client(&format, Direction::Capture, mode, None).expect("init");
        let event = client.set_get_eventhandle().expect("event");
        let capture = client.get_audiocaptureclient().expect("capture client");
        client.start_stream().expect("start");
        let started = Instant::now();
        let mut data = Vec::new();
        let mut bytes = Vec::new();
        while started.elapsed() < Duration::from_secs(seconds) {
            let _ = event.wait_for_event(200);
            while let Ok(Some(frames)) = capture.get_next_packet_size() {
                if frames == 0 {
                    break;
                }
                bytes.resize(frames as usize * 8, 0);
                let Ok((got, _)) = capture.read_from_device(&mut bytes) else { break };
                data.extend_from_slice(&bytes[..got as usize * 8]);
            }
        }
        let _ = client.stop_stream();
        let mut wav = Vec::new();
        let len = data.len() as u32;
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + len).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&3u16.to_le_bytes()); // IEEE float
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&RATE.to_le_bytes());
        wav.extend_from_slice(&(RATE * 8).to_le_bytes());
        wav.extend_from_slice(&8u16.to_le_bytes());
        wav.extend_from_slice(&32u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&len.to_le_bytes());
        wav.extend_from_slice(&data);
        std::fs::write(file, wav).expect("write the file");
        println!("saved {:.1} s to {file}", data.len() as f64 / 8.0 / RATE as f64);
    }

    /// `surround_probe periods`: the shared-mode engine periods each device
    /// allows (smaller means less delay), in frames and milliseconds.
    fn periods() {
        let _ = wasapi::initialize_mta();
        let enumerator = DeviceEnumerator::new().expect("device enumerator");
        for direction in [Direction::Render, Direction::Capture] {
            let collection = enumerator.get_device_collection(direction).expect("devices");
            for index in 0..collection.get_nbr_devices().expect("device count") {
                let Ok(device) = collection.get_device_at_index(index) else { continue };
                let name = device.get_friendlyname().unwrap_or_default();
                if !name.contains("A50") && !name.contains("Boom-Box") {
                    continue;
                }
                let Ok(client) = device.get_iaudioclient() else { continue };
                let Ok(mix) = client.get_mixformat() else { continue };
                let rate = mix.get_samplespersec() as f32 / 1000.0;
                match client.get_shared_mode_engine_period(&mix) {
                    Ok(p) => println!(
                        "{name:<45} default {} ({:.2} ms)  min {} ({:.2} ms)  step {}",
                        p.default, p.default as f32 / rate, p.min, p.min as f32 / rate, p.fundamental
                    ),
                    Err(err) => println!("{name:<45} {err}"),
                }
            }
        }
    }

    /// `surround_probe clocks`: play silence to every playback device at once
    /// for 10 s and report how fast each one really takes audio.
    fn clocks() {
        let _ = wasapi::initialize_mta();
        let enumerator = DeviceEnumerator::new().expect("device enumerator");
        let collection = enumerator.get_device_collection(Direction::Render).expect("devices");
        let count = collection.get_nbr_devices().expect("device count");
        let mut threads = Vec::new();
        for index in 0..count {
            let device = collection.get_device_at_index(index).expect("device");
            let name = device.get_friendlyname().unwrap_or_default();
            let id = device.get_id().unwrap_or_default();
            threads.push(std::thread::spawn(move || {
                let _ = wasapi::initialize_mta();
                let enumerator = DeviceEnumerator::new().expect("enumerator");
                let device = enumerator.get_device(&id).expect("device");
                let result = (|| -> Result<f64, String> {
                    let mut client = device.get_iaudioclient().map_err(|e| e.to_string())?;
                    let format = WaveFormat::new(32, 32, SampleType::Float, RATE as usize, 2, None);
                    let mode = StreamMode::EventsShared { autoconvert: true, buffer_duration_hns: 200_000 };
                    client.initialize_client(&format, Direction::Render, mode, None).map_err(|e| e.to_string())?;
                    let event = client.set_get_eventhandle().map_err(|e| e.to_string())?;
                    let render = client.get_audiorenderclient().map_err(|e| e.to_string())?;
                    client.start_stream().map_err(|e| e.to_string())?;
                    let started = Instant::now();
                    let mut written: u64 = 0;
                    let mut mark: Option<(Instant, u64)> = None;
                    let mut end = (Instant::now(), 0u64);
                    let silence = vec![0u8; 48_000 * 8];
                    while started.elapsed() < Duration::from_secs(10) {
                        let _ = event.wait_for_event(100);
                        let frames = client.get_available_space_in_frames().unwrap_or(0) as usize;
                        if frames > 0 {
                            render.write_to_device(&silence[..frames * 8], None).map_err(|e| e.to_string())?;
                            written += frames as u64;
                            let now = Instant::now();
                            if mark.is_none() && started.elapsed() >= Duration::from_secs(2) {
                                mark = Some((now, written));
                            }
                            end = (now, written);
                        }
                    }
                    let _ = client.stop_stream();
                    let (t0, f0) = mark.ok_or("no audio taken")?;
                    Ok((end.1 - f0) as f64 / end.0.duration_since(t0).as_secs_f64())
                })();
                match result {
                    Ok(rate) => println!("{name:<55} {rate:>7.0}/s ({:+.3}%)", (rate / 48_000.0 - 1.0) * 100.0),
                    Err(err) => println!("{name:<55} could not open: {err}"),
                }
            }));
        }
        for thread in threads {
            let _ = thread.join();
        }
    }

    /// `surround_probe timing <pid>`: record a running app for 10 s the way
    /// Boom-Box does and report how evenly its packets arrive.
    fn timing(pid: u32) {
        let _ = wasapi::initialize_mta();
        let mut client = AudioClient::new_application_loopback_client(pid, true).expect("process loopback");
        let format = WaveFormat::new(32, 32, SampleType::Float, RATE as usize, 2, None);
        let mode = StreamMode::EventsShared { autoconvert: true, buffer_duration_hns: 200_000 };
        client.initialize_client(&format, Direction::Capture, mode, None).expect("init");
        let event = client.set_get_eventhandle().expect("event");
        let capture = client.get_audiocaptureclient().expect("capture client");
        client.start_stream().expect("start");
        let started = Instant::now();
        let mut last = Instant::now();
        let mut gaps = Vec::new();
        let mut sizes = std::collections::BTreeMap::<u32, u32>::new();
        let (mut frames_total, mut silent, mut disc, mut peak) = (0u64, 0u32, 0u32, 0f32);
        // The level of a fake "Boom-Box" reserve: +packet, -480 every 10 ms.
        let mut reserve = 720i64;
        let mut lowest = i64::MAX;
        let mut tick = Instant::now();
        let mut bytes = Vec::new();
        let mut mark: Option<(Instant, u64)> = None;
        let mut end = (Instant::now(), 0u64);
        while started.elapsed() < Duration::from_secs(20) {
            let _ = event.wait_for_event(200);
            while tick.elapsed() >= Duration::from_millis(10) {
                tick += Duration::from_millis(10);
                reserve -= 480;
                lowest = lowest.min(reserve);
            }
            while let Ok(Some(frames)) = capture.get_next_packet_size() {
                if frames == 0 {
                    break;
                }
                bytes.resize(frames as usize * 8, 0);
                let Ok((got, info)) = capture.read_from_device(&mut bytes) else { break };
                let now = Instant::now();
                gaps.push(now.duration_since(last).as_secs_f32() * 1000.0);
                last = now;
                *sizes.entry(got).or_default() += 1;
                frames_total += got as u64;
                reserve += got as i64;
                if mark.is_none() && started.elapsed() >= Duration::from_secs(1) {
                    mark = Some((now, frames_total));
                }
                end = (now, frames_total);
                if info.flags.silent {
                    silent += 1;
                }
                if info.flags.data_discontinuity {
                    disc += 1;
                }
                for s in bytes[..got as usize * 8].chunks_exact(4) {
                    peak = peak.max(f32::from_le_bytes([s[0], s[1], s[2], s[3]]).abs());
                }
            }
        }
        let _ = client.stop_stream();
        gaps.remove(0);
        gaps.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let pct = |p: f32| gaps[((gaps.len() - 1) as f32 * p) as usize];
        println!("packets {} frames {} ({:.3} s of audio in 10 s) peak {peak:.3} silent-flag {silent} discontinuities {disc}",
            gaps.len() + 1, frames_total, frames_total as f64 / 48_000.0);
        println!("gap ms: median {:.1} p90 {:.1} p99 {:.1} max {:.1}", pct(0.5), pct(0.9), pct(0.99), pct(1.0));
        println!("packet sizes: {sizes:?}");
        if let Some((t0, f0)) = mark {
            let rate = (end.1 - f0) as f64 / end.0.duration_since(t0).as_secs_f64();
            println!("steady rate {rate:.0} frames/s ({:+.2}% from 48000)", (rate / 48_000.0 - 1.0) * 100.0);
        }
        println!("lowest level of a 720-frame reserve read 480 every 10 ms: {lowest}");
    }

    fn run(part: &str) {
        let _ = wasapi::initialize_mta();
        let exe = std::env::current_exe().expect("own path");
        let mut child = std::process::Command::new(exe)
            .args(["play", part])
            .spawn()
            .expect("start the player");
        std::thread::sleep(Duration::from_millis(800));

        let mut client = AudioClient::new_application_loopback_client(child.id(), true)
            .expect("process loopback");
        let format = WaveFormat::new(32, 32, SampleType::Float, RATE as usize, CHANNELS, Some(MASK_7_1));
        let mode = StreamMode::EventsShared { autoconvert: true, buffer_duration_hns: 200_000 };
        client
            .initialize_client(&format, Direction::Capture, mode, None)
            .expect("7.1 process loopback");
        let event = client.set_get_eventhandle().expect("event");
        let capture = client.get_audiocaptureclient().expect("capture client");
        client.start_stream().expect("start capture");

        let mut channels = vec![Vec::<f32>::new(); CHANNELS];
        let started = Instant::now();
        let mut bytes = Vec::new();
        while started.elapsed() < Duration::from_secs(4) {
            let _ = event.wait_for_event(200);
            while let Ok(Some(frames)) = capture.get_next_packet_size() {
                if frames == 0 {
                    break;
                }
                bytes.resize(frames as usize * CHANNELS * 4, 0);
                let Ok((got, _)) = capture.read_from_device(&mut bytes) else { break };
                for frame in bytes[..got as usize * CHANNELS * 4].chunks_exact(CHANNELS * 4) {
                    for (ch, sample) in frame.chunks_exact(4).enumerate() {
                        channels[ch].push(f32::from_le_bytes([sample[0], sample[1], sample[2], sample[3]]));
                    }
                }
            }
        }
        let _ = client.stop_stream();
        let _ = child.wait();

        println!("captured {} frames per channel", channels[0].len());
        println!("tone level (dB) in each captured channel; rows = tone sent on, columns = captured channel");
        print!("{:>10}", "sent \\ got");
        for name in NAMES {
            print!("{name:>7}");
        }
        println!();
        for (sent, tone) in TONES.iter().enumerate() {
            print!("{:>10}", NAMES[sent]);
            for got in &channels {
                let level = goertzel(got, *tone);
                let db = 20.0 * level.max(1e-6).log10();
                print!("{db:>7.0}");
            }
            println!();
        }
    }

    /// Amplitude of one frequency in a signal.
    fn goertzel(signal: &[f32], freq: f32) -> f32 {
        if signal.is_empty() {
            return 0.0;
        }
        let w = std::f32::consts::TAU * freq / RATE as f32;
        let coeff = 2.0 * w.cos();
        let (mut s1, mut s2) = (0.0f32, 0.0f32);
        for &x in signal {
            let s0 = x + coeff * s1 - s2;
            s2 = s1;
            s1 = s0;
        }
        let power = s1 * s1 + s2 * s2 - coeff * s1 * s2;
        2.0 * power.max(0.0).sqrt() / signal.len() as f32
    }
}
