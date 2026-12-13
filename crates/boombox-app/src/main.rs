// Copyright (C) 2026 BoomBox contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! BoomBox opens one window, talks to the audio backend, and stays on this computer.
//!
//! On Windows the program is a GUI app, so double-clicking it does not open a
//! console. Logs still go to the BoomBox log file. `--console` opens one for debugging.

#![cfg_attr(windows, windows_subsystem = "windows")]

mod i18n;
mod theme;
mod ui;
mod update;

use std::io::{self, Write};

use boombox_config::Config;
use ui::BoomBoxApp;

fn main() -> eframe::Result {
    match boombox_config::migrate_legacy_config() {
        Ok(true) => log::info!("copied settings from the old Keel folder"),
        Ok(false) => {}
        Err(err) => log::warn!("could not copy the old Keel settings: {err}"),
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let help = args.iter().any(|arg| arg == "--help" || arg == "-h");
    let console = args.iter().any(|arg| arg == "--console");
    let headless = args.iter().any(|arg| arg == "--headless");
    if console || help || headless {
        open_debug_console();
    }
    if help {
        let text = "\
Boom-Box — local audio channels

Usage: BoomBox [--background] [--console] [--headless]

--background   Start without asking for attention (used by login autostart)
--console      Open a console and show the log there as well as in the log file
--headless     Run the audio engine without the window; press Enter to stop
--help         Show this text";
        println!("{text}");
        #[cfg(windows)]
        write_console(text);
        return Ok(());
    }
    init_log();
    let _instance_lock = match boombox_config::InstanceLock::acquire() {
        Ok(lock) => lock,
        Err(err) => {
            log::info!("{err}");
            // Starting it again should bring the running window forward.
            #[cfg(windows)]
            if !args.iter().any(|arg| arg == "--background") {
                raise_existing_window();
            }
            return Ok(());
        }
    };

    if headless {
        let config = match Config::load_or_default(&boombox_config::config_path()) {
            Ok(config) => config,
            Err(err) => {
                log::error!("settings file: {err}");
                if let Some(copy) = Config::keep_unreadable(&boombox_config::config_path()) {
                    log::error!("kept the unreadable settings as {}", copy.display());
                }
                Config::default()
            }
        };
        match boombox_backend::Session::start(&config) {
            Ok(session) => {
                log::info!("headless audio engine running; press Enter to stop");
                let mut line = String::new();
                let _ = io::stdin().read_line(&mut line);
                drop(session);
                log::info!("headless audio engine stopped");
            }
            Err(err) => log::error!("headless audio engine failed: {err}"),
        }
        return Ok(());
    }

    let background = args.iter().any(|arg| arg == "--background");
    let icon = app_icon();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1500.0, 960.0])
            .with_min_inner_size([1200.0, 760.0])
            .with_title("Boom-Box")
            .with_icon(icon)
            .with_visible(!background),
        ..Default::default()
    };
    eframe::run_native(
        "Boom-Box",
        options,
        Box::new(move |cc| {
            let app = BoomBoxApp::new(cc, background);
            theme::apply(&cc.egui_ctx, &app.colors());
            Ok(Box::new(app))
        }),
    )
}

/// `--console` asks for a real console. A GUI subsystem program does not get
/// one from Windows, so this allocates it and points the standard handles at it
/// before any log line is written.
#[cfg(windows)]
fn open_debug_console() {
    unsafe extern "system" {
        fn AllocConsole() -> i32;
        fn CreateFileW(
            name: *const u16,
            access: u32,
            share: u32,
            security: *mut core::ffi::c_void,
            disposition: u32,
            flags: u32,
            template: *mut core::ffi::c_void,
        ) -> *mut core::ffi::c_void;
        fn SetStdHandle(kind: u32, handle: *mut core::ffi::c_void) -> i32;
    }
    unsafe {
        if AllocConsole() == 0 {
            return;
        }
        let name: Vec<u16> = "CONOUT$\0".encode_utf16().collect();
        let handle = CreateFileW(
            name.as_ptr(),
            0x8000_0000 | 0x4000_0000,
            1 | 2,
            std::ptr::null_mut(),
            3,
            0,
            std::ptr::null_mut(),
        );
        if handle.is_null() || handle == (-1isize as *mut core::ffi::c_void) {
            return;
        }
        // -11 is STD_OUTPUT_HANDLE, -12 is STD_ERROR_HANDLE.
        SetStdHandle(0xFFFF_FFF5, handle);
        SetStdHandle(0xFFFF_FFF4, handle);
    }
}

#[cfg(not(windows))]
fn open_debug_console() {}

#[cfg(windows)]
fn write_console(text: &str) {
    if let Ok(mut file) = std::fs::OpenOptions::new().write(true).open("CONOUT$") {
        let _ = file.write_all(text.as_bytes());
        let _ = file.write_all(b"\r\n");
        let _ = file.flush();
    }
}

#[cfg(windows)]
fn raise_existing_window() {
    #[link(name = "user32")]
    extern "system" {
        fn FindWindowW(class: *const u16, title: *const u16) -> isize;
        fn ShowWindow(hwnd: isize, cmd: i32) -> i32;
        fn SetForegroundWindow(hwnd: isize) -> i32;
    }
    let title: Vec<u16> = "Boom-Box\0".encode_utf16().collect();
    // SAFETY: plain Win32 calls with a valid null-terminated title.
    unsafe {
        let hwnd = FindWindowW(std::ptr::null(), title.as_ptr());
        if hwnd != 0 {
            ShowWindow(hwnd, 9); // SW_RESTORE
            SetForegroundWindow(hwnd);
        }
    }
}

fn init_log() {
    let dir = boombox_config::log_dir();
    if let Err(err) = std::fs::create_dir_all(&dir) {
        eprintln!("Boom-Box could not create {}: {err}", dir.display());
    }
    let path = dir.join("boombox.log");
    // The mixer logs metrics every second. Rotate before appending so a long
    // session cannot leave a multi-hundred-megabyte log behind.
    const LOG_MAX_BYTES: u64 = 10 * 1024 * 1024;
    if let Ok(meta) = std::fs::metadata(&path) {
        if meta.len() > LOG_MAX_BYTES {
            let old = dir.join("boombox.log.old");
            let _ = std::fs::remove_file(&old);
            let _ = std::fs::rename(&path, &old);
        }
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .ok();
    let mut builder =
        env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"));
    if let Some(file) = file {
        builder.target(env_logger::Target::Pipe(Box::new(Tee { file })));
        install_panic_log(path.clone());
    }
    let _ = builder.try_init();
    log::info!(
        "Boom-Box {} starting. log={} settings={}",
        env!("CARGO_PKG_VERSION"),
        path.display(),
        boombox_config::config_path().display()
    );
    if let Ok(exe) = std::env::current_exe() {
        log::info!("exe {}", exe.display());
    }
}

fn install_panic_log(path: std::path::PathBuf) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let line = match info.location() {
            Some(loc) => format!("panic at {}:{}: {info}\n", loc.file(), loc.line()),
            None => format!("panic: {info}\n"),
        };
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        {
            let _ = file.write_all(line.as_bytes());
            let _ = file.flush();
        }
        previous(info);
    }));
}

struct Tee {
    file: std::fs::File,
}

impl Write for Tee {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let _ = io::stderr().write(buf);
        let wrote = self.file.write(buf)?;
        let _ = self.file.flush();
        Ok(wrote)
    }

    fn flush(&mut self) -> io::Result<()> {
        let _ = io::stderr().flush();
        self.file.flush()
    }
}

/// A small original mark: a charcoal tile and a bright chevron.
fn app_icon() -> egui::IconData {
    let size = 64u32;
    let mut rgba = vec![0u8; (size * size * 4) as usize];
    for y in 0..size {
        for x in 0..size {
            let i = ((y * size + x) * 4) as usize;
            let dx = x as i32 - 32;
            let dy = y as i32 - 32;
            let inside = dx.abs() < 26 && dy.abs() < 26;
            if !inside {
                continue;
            }
            rgba[i] = 20;
            rgba[i + 1] = 24;
            rgba[i + 2] = 28;
            rgba[i + 3] = 255;
            // Chevron pointing down, the "boombox" of the mark.
            let nx = (x as f32 - 32.0) / 22.0;
            let ny = (y as f32 - 28.0) / 18.0;
            let edge = (nx.abs() * 0.9 + 0.15 - ny).abs();
            if ny > -0.2 && ny < 0.85 && edge < 0.16 {
                rgba[i] = 70;
                rgba[i + 1] = 224;
                rgba[i + 2] = 122;
            }
        }
    }
    egui::IconData {
        rgba,
        width: size,
        height: size,
    }
}
