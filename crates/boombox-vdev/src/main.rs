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
//! device to a recording device like a virtual cable (default: Game=Mic and
//! Chat=Stream). Everything else played is dropped; unjoined inputs are
//! silent.
//!
//! Windows tends to make a new sound card a default device by itself. While
//! this runs, any default Windows moves onto a Boom-Box device is put back.
//!
//! Run it, then in another terminal attach each card:
//!     usbip attach -r 127.0.0.1 -b 1-1      (and 1-2 ... 1-7)
//! and to remove them again:
//!     usbip detach --all
//!
//! See docs/VIRTUAL-DEVICES.md.

mod descriptors;
mod usbip;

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
        cables = vec!["Game=Mic".into(), "Chat=Stream".into()];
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

    #[cfg(windows)]
    thread::spawn(guard::run);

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

/// Keeps Windows from making a Boom-Box device a default on its own.
#[cfg(windows)]
mod guard {
    use std::thread;
    use std::time::Duration;
    use wasapi::{DeviceEnumerator, Direction, Role};

    const ROLES: [(Role, i32); 3] = [
        (Role::Console, 0),
        (Role::Multimedia, 1),
        (Role::Communications, 2),
    ];

    /// (id, friendly name) of a default device.
    fn current(direction: Direction, role: Role) -> Option<(String, String)> {
        let device = DeviceEnumerator::new()
            .ok()?
            .get_default_device_for_role(direction, role)
            .ok()?;
        Some((
            device.get_id().ok()?,
            device.get_friendlyname().unwrap_or_default(),
        ))
    }

    fn is_ours(name: &str) -> bool {
        name.contains("Boom-Box")
    }

    pub fn run() {
        let _ = wasapi::initialize_mta();
        let directions = [Direction::Render, Direction::Capture];
        // What each default was before Windows changed it to one of ours.
        let mut kept: Vec<Option<(String, String)>> = Vec::new();
        for direction in directions {
            for (role, _) in ROLES {
                kept.push(current(direction, role).filter(|(_, name)| !is_ours(name)));
            }
        }
        loop {
            thread::sleep(Duration::from_millis(500));
            let mut slot = 0;
            for direction in directions {
                for (role, number) in ROLES {
                    let now = current(direction, role);
                    match (&now, &kept[slot]) {
                        (Some((_, name)), Some((old_id, old_name))) if is_ours(name) => {
                            match boombox_backend::set_default_endpoint(old_id, number) {
                                Ok(()) => eprintln!("guard: Windows made {name} a default ({direction:?}, {role:?}); put {old_name} back"),
                                Err(err) => eprintln!("guard: could not put {old_name} back: {err}"),
                            }
                        }
                        (Some((_, name)), _) if !is_ours(name) => kept[slot] = now.clone(),
                        _ => {}
                    }
                    slot += 1;
                }
            }
        }
    }
}
