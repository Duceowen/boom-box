//! Prototype: Boom-Box's own audio devices with no driver of our own.
//!
//! This program pretends to be a USB sound card and offers it over USB/IP
//! on 127.0.0.1 only. With usbip-win2 installed, attaching it makes Windows'
//! own (Microsoft-signed) USB audio driver create a playback device and a
//! microphone for it. Whatever is played to the speaker comes back out of
//! the microphone, like a virtual cable.
//!
//! Run it, then in another terminal:
//!     usbip attach -r 127.0.0.1 -b 1-1
//! and to remove the device again:
//!     usbip detach -p <port shown by "usbip port">
//!
//! See docs/VIRTUAL-DEVICES.md.

mod descriptors;
mod usbip;

use std::net::TcpListener;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;

fn main() {
    let port: u16 = std::env::args()
        .skip_while(|a| a != "--port")
        .nth(1)
        .and_then(|p| p.parse().ok())
        .unwrap_or(3240);
    let listener = match TcpListener::bind(("127.0.0.1", port)) {
        Ok(listener) => listener,
        Err(err) => {
            eprintln!("could not listen on 127.0.0.1:{port}: {err}");
            std::process::exit(1);
        }
    };
    eprintln!("Boom-Box prototype sound card on 127.0.0.1:{port}, bus id {}", usbip::BUS_ID);
    eprintln!("attach it with: usbip attach -r 127.0.0.1 -b {}", usbip::BUS_ID);

    let card = usbip::Card::new();
    {
        let card = card.clone();
        thread::spawn(move || {
            let mut last = (0, 0, 0);
            loop {
                thread::sleep(Duration::from_secs(2));
                let now = (
                    card.played_packets.load(Ordering::Relaxed),
                    card.recorded_packets.load(Ordering::Relaxed),
                    card.short_packets.load(Ordering::Relaxed),
                );
                let peak = card.played_peak.swap(0, Ordering::Relaxed);
                if now != last {
                    eprintln!(
                        "played {}/s, recorded {}/s, recorded short {}, played peak {:.1} dBFS",
                        (now.0 - last.0) / 2,
                        (now.1 - last.1) / 2,
                        now.2 - last.2,
                        20.0 * (peak.max(1) as f32 / 32768.0).log10()
                    );
                }
                last = now;
            }
        });
    }
    if let Err(err) = usbip::serve(listener, card) {
        eprintln!("server stopped: {err}");
    }
}
