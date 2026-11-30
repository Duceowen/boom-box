// Copyright (C) 2026 Boom-Box contributors
// SPDX-License-Identifier: GPL-3.0-or-later

#![cfg(windows)]

//! Read-only Windows audio-session audit.

use std::path::Path;

use wasapi::{DeviceEnumerator, Direction};
use windows::core::{Interface, PWSTR};
use windows::Win32::Media::Audio::Endpoints::IAudioMeterInformation;
use windows::Win32::Media::Audio::{
    AudioSessionStateActive, AudioSessionStateExpired, AudioSessionStateInactive,
    IAudioSessionControl2, IAudioSessionManager2, IMMDeviceEnumerator, ISimpleAudioVolume,
    MMDeviceEnumerator,
};
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_ALL};

fn take_pwstr(value: PWSTR) -> String {
    let text = unsafe { value.to_string() }.unwrap_or_default();
    if !value.is_null() {
        unsafe { CoTaskMemFree(Some(value.0.cast())) };
    }
    text
}

fn process_image(pid: u32) -> String {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return "<unknown>".into();
        };
        let mut buffer = [0u16; 1024];
        let mut length = buffer.len() as u32;
        let result = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buffer.as_mut_ptr()),
            &mut length,
        );
        let _ = CloseHandle(handle);
        if result.is_ok() {
            String::from_utf16_lossy(&buffer[..length as usize])
        } else {
            "<unknown>".into()
        }
    }
}

fn file_name(path: &str) -> String {
    Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(path)
        .to_string()
}

fn state_name(state: windows::Win32::Media::Audio::AudioSessionState) -> &'static str {
    if state == AudioSessionStateActive {
        "active"
    } else if state == AudioSessionStateInactive {
        "inactive"
    } else if state == AudioSessionStateExpired {
        "expired"
    } else {
        "unknown"
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let _ = wasapi::initialize_mta();

    // Use wasapi for names/formats, windows 0.61 for session enumeration.
    let wasapi_enum = DeviceEnumerator::new()?;
    let wasapi_devices = wasapi_enum.get_device_collection(Direction::Render)?;

    let com_enum: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? };

    println!("ENDPOINT\tPID\tPROCESS\tSTATE\tPEAK\tVOL\tMUTE\tINSTANCE");
    for device in &wasapi_devices {
        let device = device?;
        let name = device
            .get_friendlyname()
            .unwrap_or_else(|_| "<unknown>".into());
        let id = device.get_id().unwrap_or_else(|_| String::new());
        println!("# ENDPOINT {name} | {id}");

        let wide: Vec<u16> = id.encode_utf16().chain(std::iter::once(0)).collect();
        let imm = match unsafe { com_enum.GetDevice(PWSTR(wide.as_ptr() as *mut u16)) } {
            Ok(d) => d,
            Err(e) => {
                println!("#   GetDevice failed: {e}");
                continue;
            }
        };
        let manager: IAudioSessionManager2 = match unsafe { imm.Activate(CLSCTX_ALL, None) } {
            Ok(m) => m,
            Err(e) => {
                println!("#   Activate failed: {e}");
                continue;
            }
        };
        let sessions = match unsafe { manager.GetSessionEnumerator() } {
            Ok(s) => s,
            Err(e) => {
                println!("#   GetSessionEnumerator failed: {e}");
                continue;
            }
        };
        let count = unsafe { sessions.GetCount()? };
        for index in 0..count {
            let control = unsafe { sessions.GetSession(index)? };
            let control2: IAudioSessionControl2 = control.cast()?;
            let pid = unsafe { control2.GetProcessId()? };
            let image = process_image(pid);
            let process = file_name(&image);
            let state = unsafe { control.GetState()? };
            let instance = take_pwstr(unsafe { control2.GetSessionInstanceIdentifier()? });

            let peak = control
                .cast::<IAudioMeterInformation>()
                .and_then(|meter| unsafe { meter.GetPeakValue() })
                .unwrap_or(f32::NAN);
            let (volume, mute) = control
                .cast::<ISimpleAudioVolume>()
                .and_then(|vol| {
                    let level = unsafe { vol.GetMasterVolume()? };
                    let muted = unsafe { vol.GetMute()? };
                    Ok::<_, windows::core::Error>((level, muted.as_bool()))
                })
                .unwrap_or((f32::NAN, false));

            println!(
                "{name}\t{pid}\t{process}\t{}\t{peak:.4}\t{volume:.4}\t{mute}\t{instance}",
                state_name(state),
            );
        }
    }
    Ok(())
}
