//! Plays a tone into one Boom-Box playback device and records one Boom-Box
//! recording device at the same time, then reports whether the tone came
//! back, how loud, at what pitch, with how many gaps, and roughly how late.
//! Only ever opens Boom-Box's own devices.
//!
//!     vdev-check [--play Game] [--record Mic] [--peak-db -12]

#[cfg(not(windows))]
fn main() {
    eprintln!("Windows only");
}

#[cfg(windows)]
fn main() {
    if let Err(err) = check::run() {
        eprintln!("check failed: {err}");
        std::process::exit(1);
    }
}

#[cfg(windows)]
mod check {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};
    use wasapi::{Device, DeviceEnumerator, Direction, SampleType, StreamMode, WaveFormat};

    /// --peak-db sets the tone's peak (default -12 dBFS).
    fn tone_peak() -> f32 {
        let db: f32 = arg("--peak-db", "-12").parse().unwrap_or(-12.0);
        10f32.powf(db / 20.0)
    }

    fn arg(name: &str, default: &str) -> String {
        let args: Vec<String> = std::env::args().collect();
        args.windows(2)
            .find(|w| w[0] == name)
            .map_or(default.to_string(), |w| w[1].clone())
    }

    /// "Boom-Box Game" for "Game"; Windows shows it as "Speakers (Boom-Box Game)".
    fn product(short: &str) -> String {
        // Windows may number a repeat name: "Speakers (2- Boom-Box Game)".
        format!("Boom-Box {short})")
    }
    const RATE: f32 = 48_000.0;
    /// --hz sets the tone's pitch (default 1000).
    fn tone_hz() -> f32 {
        arg("--hz", "1000").parse().unwrap_or(1000.0)
    }
    /// --channels 8 plays 7.1 (into Boom-Box Game); --channel N puts the
    /// tone on channel N only (0 FL, 1 FR, 2 C, 3 LFE, 4 BL, 5 BR, 6 SL, 7 SR).
    fn play_channels() -> usize {
        arg("--channels", "2").parse().unwrap_or(2)
    }
    fn tone_channel() -> Option<usize> {
        arg("--channel", "").parse().ok()
    }
    const LEAD_S: f32 = 0.5;
    const TONE_S: f32 = 2.0;
    const TAIL_S: f32 = 0.7;

    fn find(direction: Direction, name: &str) -> Result<Device, String> {
        let enumerator = DeviceEnumerator::new().map_err(|e| e.to_string())?;
        let collection = enumerator
            .get_device_collection(direction)
            .map_err(|e| e.to_string())?;
        let count = collection.get_nbr_devices().map_err(|e| e.to_string())?;
        for i in 0..count {
            let device = collection
                .get_device_at_index(i)
                .map_err(|e| e.to_string())?;
            if device.get_friendlyname().unwrap_or_default().contains(name) {
                return Ok(device);
            }
        }
        Err(format!("no {direction:?} device named {name}"))
    }

    pub fn run() -> Result<(), String> {
        let _ = wasapi::initialize_mta();
        let channels = play_channels();
        let mask = if channels == 8 { Some(0x063F) } else { None };
        let format = WaveFormat::new(32, 32, SampleType::Float, 48_000, channels, mask);
        let mode = StreamMode::EventsShared {
            autoconvert: true,
            buffer_duration_hns: 200_000,
        };

        let play_name = product(&arg("--play", "Game"));
        let record_name = product(&arg("--record", "Mic"));
        let speaker = find(Direction::Render, &play_name)?;
        println!(
            "playing to:     {}",
            speaker.get_friendlyname().unwrap_or_default()
        );
        let mut sp_client = speaker.get_iaudioclient().map_err(|e| e.to_string())?;
        if let Ok(mix) = sp_client.get_mixformat() {
            println!("Windows runs it at: {} channels, mask {:#x}", mix.get_nchannels(), mix.get_dwchannelmask());
        }
        sp_client
            .initialize_client(&format, Direction::Render, mode, None)
            .map_err(|e| e.to_string())?;
        let sp_event = sp_client.set_get_eventhandle().map_err(|e| e.to_string())?;
        let render = sp_client
            .get_audiorenderclient()
            .map_err(|e| e.to_string())?;

        let total_frames = ((LEAD_S + TONE_S + TAIL_S) * RATE) as usize;
        let tone_start = (LEAD_S * RATE) as usize;
        let tone_end = ((LEAD_S + TONE_S) * RATE) as usize;
        let signal: Vec<f32> = (0..total_frames)
            .map(|n| {
                if (tone_start..tone_end).contains(&n) {
                    tone_peak() * (std::f32::consts::TAU * tone_hz() * n as f32 / RATE).sin()
                } else {
                    0.0
                }
            })
            .collect();

        let started = Instant::now();
        let done = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();

        // The recorder opens the microphone on its own thread (audio
        // objects cannot move between threads) and starts before playback.
        let recorder = {
            let done = done.clone();
            thread::spawn(move || {
                let _ = wasapi::initialize_mta();
                let format = WaveFormat::new(32, 32, SampleType::Float, 48_000, 2, None);
                let mode = StreamMode::EventsShared {
                    autoconvert: true,
                    buffer_duration_hns: 200_000,
                };
                let opened = (|| -> Result<_, String> {
                    let mic = find(Direction::Capture, &record_name)?;
                    println!(
                        "recording from: {}",
                        mic.get_friendlyname().unwrap_or_default()
                    );
                    let mut client = mic.get_iaudioclient().map_err(|e| e.to_string())?;
                    client
                        .initialize_client(&format, Direction::Capture, mode, None)
                        .map_err(|e| e.to_string())?;
                    let event = client.set_get_eventhandle().map_err(|e| e.to_string())?;
                    let capture = client.get_audiocaptureclient().map_err(|e| e.to_string())?;
                    client.start_stream().map_err(|e| e.to_string())?;
                    Ok((client, event, capture))
                })();
                let (mic_client, mic_event, capture) = match opened {
                    Ok(parts) => {
                        let _ = ready_tx.send(Ok(()));
                        parts
                    }
                    Err(err) => {
                        let _ = ready_tx.send(Err(err));
                        return (Vec::new(), Vec::new(), Vec::new(), 0);
                    }
                };
                let mut frames: Vec<f32> = Vec::new();
                let mut right: Vec<f32> = Vec::new();
                let mut arrivals: Vec<(Duration, usize)> = Vec::new();
                let mut gaps = 0usize;
                let mut bytes = Vec::new();
                while !done.load(Ordering::Relaxed) {
                    let _ = mic_event.wait_for_event(100);
                    while let Ok(Some(n)) = capture.get_next_packet_size() {
                        if n == 0 {
                            break;
                        }
                        bytes.resize(n as usize * 8, 0);
                        let Ok((got, info)) = capture.read_from_device(&mut bytes) else {
                            break;
                        };
                        if info.flags.data_discontinuity {
                            gaps += 1;
                        }
                        for chunk in bytes[..got as usize * 8].chunks_exact(8) {
                            frames
                                .push(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
                            right.push(f32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]));
                        }
                        arrivals.push((started.elapsed(), frames.len()));
                    }
                }
                let _ = mic_client.stop_stream();
                (frames, right, arrivals, gaps)
            })
        };
        ready_rx.recv().map_err(|_| "recorder stopped")??;

        // Play: keep the device fed; note when the tone's first frame was queued.
        let buffer = sp_client.get_buffer_size().map_err(|e| e.to_string())? as usize;
        let mut written = 0usize;
        let mut tone_queued: Option<(Duration, usize)> = None;
        sp_client.start_stream().map_err(|e| e.to_string())?;
        while written < total_frames {
            let _ = sp_event.wait_for_event(100);
            let padding = sp_client.get_current_padding().map_err(|e| e.to_string())? as usize;
            let room = buffer.saturating_sub(padding).min(total_frames - written);
            if room == 0 {
                continue;
            }
            if tone_queued.is_none() && written + room > tone_start {
                // The tone starts (tone_start - written) frames into this write,
                // behind `padding` frames already waiting to play.
                tone_queued = Some((started.elapsed(), padding + tone_start - written));
            }
            let mut bytes = Vec::with_capacity(room * 4 * channels);
            for &s in &signal[written..written + room] {
                for channel in 0..channels {
                    let value = if tone_channel().is_none_or(|c| c == channel) { s } else { 0.0 };
                    bytes.extend_from_slice(&value.to_le_bytes());
                }
            }
            render
                .write_to_device(&bytes, None)
                .map_err(|e| e.to_string())?;
            written += room;
        }
        thread::sleep(Duration::from_millis(400));
        done.store(true, Ordering::Relaxed);
        let _ = sp_client.stop_stream();
        let (recorded, right, arrivals, gaps) = recorder.join().map_err(|_| "recorder panicked")?;

        report(&recorded, &arrivals, gaps, tone_queued);
        balance(&recorded, &right);
        Ok(())
    }

    /// Left against right over the loudest second: level difference and
    /// which ear the sound reached first (by cross-correlation).
    fn balance(left: &[f32], right: &[f32]) {
        let n = left.len().min(right.len());
        if n < 48_000 {
            return;
        }
        let peak = left[..n].iter().chain(&right[..n]).fold(0.0f32, |m, s| m.max(s.abs()));
        let Some(onset) = (0..n).find(|&i| left[i].abs().max(right[i].abs()) > peak * 0.3) else { return };
        let (a, b) = (onset + 9_600, (onset + 57_600).min(n - 64));
        if b <= a + 1_000 {
            return;
        }
        let rms = |x: &[f32]| (x.iter().map(|s| s * s).sum::<f32>() / x.len() as f32).sqrt().max(1e-9);
        let (l, r) = (rms(&left[a..b]), rms(&right[a..b]));
        let lag = (-48i32..=48)
            .max_by(|&x, &y| {
                let score = |d: i32| -> f32 { (a..b).map(|i| left[i] * right[(i as i32 + d) as usize]).sum() };
                score(x).total_cmp(&score(y))
            })
            .unwrap_or(0);
        println!(
            "left {:.1} dB, right {:.1} dB (left minus right {:+.1} dB); right ear later by {} samples ({:.2} ms)",
            20.0 * l.log10(),
            20.0 * r.log10(),
            20.0 * (l / r).log10(),
            lag,
            lag as f32 / 48.0
        );
    }

    fn report(        rec: &[f32],
        arrivals: &[(Duration, usize)],
        gaps: usize,
        tone_queued: Option<(Duration, usize)>,
    ) {
        println!(
            "recorded {:.2} s, capture discontinuities: {gaps}",
            rec.len() as f32 / RATE
        );
        let threshold = tone_peak() * 0.3;
        let Some(onset) = rec.iter().position(|s| s.abs() > threshold) else {
            println!("RESULT: no tone came back");
            return;
        };
        let end = rec
            .iter()
            .rposition(|s| s.abs() > threshold)
            .unwrap_or(onset);
        let heard_s = (end - onset) as f32 / RATE;
        // The middle of the tone, away from its edges.
        let a = onset + (0.2 * RATE) as usize;
        let b = end.saturating_sub((0.2 * RATE) as usize).max(a + 1);
        let mid = &rec[a..b];
        let rms = (mid.iter().map(|s| s * s).sum::<f32>() / mid.len() as f32).sqrt();
        let crossings = mid.windows(2).filter(|w| w[0] < 0.0 && w[1] >= 0.0).count();
        let hz = crossings as f32 / (mid.len() as f32 / RATE);
        // Gaps: runs of 2 ms or more that are near silent inside the tone.
        let run = (0.002 * RATE) as usize;
        let mut dropouts = 0;
        let mut quiet = 0;
        for s in mid {
            if s.abs() < 0.01 {
                quiet += 1;
                if quiet == run {
                    dropouts += 1;
                }
            } else {
                quiet = 0;
            }
        }
        println!(
            "tone back: {:.2} s long, {:.1} dBFS RMS (sent {:.1}), {:.0} Hz (sent {:.0}), dropouts {}",
            heard_s,
            20.0 * rms.max(1e-9).log10(),
            20.0 * (tone_peak() / 2f32.sqrt()).log10(),
            hz,
            tone_hz(),
            dropouts
        );
        // Latency: when the onset frame arrived, minus when the tone should
        // have started playing (queue time + frames already waiting).
        if let (Some((queued_at, ahead)), Some(&(arrived_at, _))) = (
            tone_queued,
            arrivals.iter().find(|(_, count)| *count > onset),
        ) {
            let plays_at = queued_at + Duration::from_secs_f32(ahead as f32 / RATE);
            let latency = arrived_at.saturating_sub(plays_at);
            println!(
                "approximate speaker-to-microphone delay: {:.0} ms",
                latency.as_secs_f32() * 1000.0
            );
        }
    }
}
