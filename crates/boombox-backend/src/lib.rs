// Copyright (C) 2026 BoomBox contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! How BoomBox talks to the operating system.
//!
//! The mixer itself lives in `boombox-engine` and does not know about sound
//! cards. This crate is the only place that does.
//!
//! On Linux, BoomBox asks PipeWire (through the PulseAudio compatibility service
//! that ships with it) for virtual devices, then records each one, runs the
//! mixer, and plays the result to the headphones.
//!
//! On Windows, BoomBox does not ship a driver. It captures each program with the
//! per-process loopback API, runs the same mixer, and plays the result to the
//! real headset. A virtual microphone or a guaranteed single copy of the
//! sound still needs an endpoint, which a normal program cannot create.
//! `docs/WINDOWS-AUDIO.md` is the full account.

mod model;
mod winplan;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
mod unsupported;
#[cfg(target_os = "windows")]
mod windows;

pub use model::{AudioDevice, HostOptions, Snapshot};
pub use winplan::{looks_like_user_cable, suggest_silent_sink};

#[cfg(target_os = "linux")]
pub use linux::{set_start_on_login, Session};
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub use unsupported::{set_start_on_login, Session};
#[cfg(target_os = "windows")]
pub use windows::{set_default_endpoint, set_start_on_login, Session};
