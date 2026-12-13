//! Prototype: Boom-Box's own audio devices with no driver of our own.
//!
//! This program pretends to be seven USB sound cards and offers them over
//! USB/IP on 127.0.0.1 only. With usbip-win2 installed, attaching them makes
//! Windows' own (Microsoft-signed) USB audio driver create:
//!
//! - playback devices "Boom-Box Game", "Chat", "Media", "Aux", "Silent"
//! - recording devices (line inputs) "Boom-Box Mic", "Boom-Box Stream"
//!
//! Until the engine is connected, `--cable <speaker>=<line>` joins a playback
//! device to a recording device like a virtual cable (default: Chat=Mic and
//! Media=Stream; Game is 7.1 and cannot be cabled to a stereo input).`n//! Everything else played is dropped; unjoined inputs are
//! silent.
//!
//! This is a test tool. Boom-Box itself runs the same server when its
//! "Boom-Box devices" setting is on, and that also stops Windows making the
//! new devices defaults by itself, which this tool does not.
//!
//! Run it, then in another terminal attach each card:
//!     usbip attach -r 127.0.0.1 -b 1-1      (and 1-2 ... 1-7)
//! and to remove them again:
//!     usbip detach --all
//!
//! See docs/VIRTUAL-DEVICES.md.

use boombox_vdev::{descriptors, usbip};

use std::net::TcpListener;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

fn arg_values(name: &str) -> Vec<String> {
    let args: Vec<String> = std::env::args().collect();
    args.windows(2)
        .filter(|w| w[0] == name)
        .map(|w| w[1].clone())
        .collect()
}

fn main() {
    let port: u16 = arg_values("--port")
        .first()
        .and_then(|p| p.parse().ok())
        .unwrap_or(3240);
    let mut cables = arg_values("--cable");
    if cables.is_empty() {
        cables = vec!["Chat=Mic".into(), "Media=Stream".into()];
    }

    let specs = descriptors::boombox_cards();
    let mut pipes: Vec<Arc<usbip::Pipe>> = specs.iter().map(|_| usbip::Pipe::new()).collect();
    for cable in &cables {
        let Some((from, to)) = cable.split_once('=') else {
            eprintln!("--cable wants <speaker>=<line>, got {cable}");
            std::process::exit(2);
        };
        let find = |name: &str, flow| {
            specs
                .iter()
                .position(|s| short_name(&s.product).eq_ignore_ascii_case(name) && s.flow == flow)
        };
        match (
            find(from, descriptors::Flow::Speaker),
            find(to, descriptors::Flow::Line),
        ) {
            (Some(a), Some(b)) => pipes[b] = pipes[a].clone(),
            _ => {
                eprintln!("no such cable: {cable} (speakers: Game Chat Media Aux Silent; lines: Mic Stream)");
                std::process::exit(2);
            }
        }
    }
    let cards: Vec<Arc<usbip::Card>> = specs
        .iter()
        .zip(pipes)
        .map(|(spec, pipe)| usbip::Card::new(spec.clone(), pipe))
        .collect();

    let listener = match TcpListener::bind(("127.0.0.1", port)) {
        Ok(listener) => listener,
        Err(err) => {
            eprintln!("could not listen on 127.0.0.1:{port}: {err}");
            std::process::exit(1);
        }
    };
    eprintln!("Boom-Box prototype devices on 127.0.0.1:{port}:");
    for (i, card) in cards.iter().enumerate() {
        eprintln!(
            "  {}  {:<16} {:?}",
            usbip::bus_id(i),
            card.spec.product,
            card.spec.flow
        );
    }
    eprintln!("cables: {}", cables.join(", "));

    {
        let cards = cards.clone();
        thread::spawn(move || {
            let mut last: Vec<u64> = vec![0; cards.len()];
            loop {
                thread::sleep(Duration::from_secs(2));
                let mut parts = Vec::new();
                for (i, card) in cards.iter().enumerate() {
                    let now = card.packets.load(Ordering::Relaxed);
                    let peak = card.peak.swap(0, Ordering::Relaxed);
                    let short = card.short_packets.swap(0, Ordering::Relaxed);
                    if now != last[i] {
                        let mut part = format!(
                            "{} {}/s",
                            short_name(&card.spec.product),
                            (now - last[i]) / 2
                        );
                        if card.spec.flow == descriptors::Flow::Speaker {
                            part += &format!(
                                " peak {:.1} dBFS",
                                20.0 * (peak.max(1) as f32 / 32768.0).log10()
                            );
                            if card.spec.channels() > 2 {
                                let slots: Vec<String> = card
                                    .slot_peaks
                                    .iter()
                                    .take(card.spec.channels())
                                    .map(|slot| {
                                        let level = slot.swap(0, Ordering::Relaxed).max(1) as f32;
                                        format!("{:.0}", 20.0 * (level / 32768.0).log10())
                                    })
                                    .collect();
                                part += &format!(" slots [{}]", slots.join(" "));
                            }
                        } else if short > 0 {
                            part += &format!(" short {short}");
                        }
                        parts.push(part);
                    }
                    last[i] = now;
                }
                if !parts.is_empty() {
                    eprintln!("{}", parts.join(" | "));
                }
            }
        });
    }
    if let Err(err) = usbip::serve(listener, Arc::new(cards)) {
        eprintln!("server stopped: {err}");
    }
}

fn short_name(product: &str) -> &str {
    product.trim_start_matches("Boom-Box ")
}
