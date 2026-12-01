// Copyright (C) 2026 Boom-Box contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Per-app output device, via the undocumented policy class Windows itself uses.
//!
//! The class is `Windows.Media.Internal.AudioPolicyConfig`. It is not in the
//! SDK. The method slots below are the ones checked against the Windows 10
//! 21H2 and Windows 11 layouts: three `IUnknown` methods, three `IInspectable`
//! methods, nineteen internal methods, then `SetPersistedDefaultAudioEndpoint`.
//! Two interface ids exist; we try the current one and then the older one.
//! A failure is returned to the caller. Nothing here guesses a slot.

use std::ffi::c_void;

use windows::core::{Interface, GUID, HSTRING};

use crate::winplan::{
    wrap_render_device_id, POLICY_CLASS, POLICY_IID_CURRENT, POLICY_IID_DOWNLEVEL, POLICY_SET_SLOT,
};

// raw-dylib records the DLL name in the executable. MinGW has no import
// library for this API set, and a normal -l link fails the portable build.
#[link(name = "api-ms-win-core-winrt-l1-1-0", kind = "raw-dylib")]
extern "system" {
    fn RoGetActivationFactory(
        activatableclassid: *mut c_void,
        iid: *const GUID,
        factory: *mut *mut c_void,
    ) -> i32;
}

type SetEndpoint = unsafe extern "system" fn(
    this: *mut c_void,
    process_id: u32,
    flow: i32,
    role: i32,
    device: *mut c_void,
) -> i32;

const E_RENDER: i32 = 0;
const ROLES: [i32; 3] = [0, 1, 2];

#[derive(Clone, Debug)]
pub struct SessionInfo {
    pub pid: u32,
    pub device_id: String,
    pub instance: String,
    pub display: String,
    pub active: bool,
    pub state: u32,
    pub peak: f32,
}

pub fn list_sessions() -> Vec<SessionInfo> {
    use windows::Win32::Media::Audio::{
        eRender, AudioSessionStateActive, IAudioSessionControl2, IAudioSessionManager2,
        IMMDeviceEnumerator, MMDeviceEnumerator, DEVICE_STATE_ACTIVE,
    };
    use windows::Win32::Media::Audio::Endpoints::IAudioMeterInformation;
    use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};
    let mut out = Vec::new();
    unsafe {
        let Ok(enumerator): Result<IMMDeviceEnumerator, _> =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
        else {
            return out;
        };
        let Ok(devices) = enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) else {
            return out;
        };
        let Ok(count) = devices.GetCount() else {
            return out;
        };
        for index in 0..count {
            let Ok(device) = devices.Item(index) else {
                continue;
            };
            let device_id = take_pwstr(device.GetId().ok());
            let Ok(manager): Result<IAudioSessionManager2, _> = device.Activate(CLSCTX_ALL, None)
            else {
                continue;
            };
            let Ok(sessions) = manager.GetSessionEnumerator() else {
                continue;
            };
            let Ok(session_count) = sessions.GetCount() else {
                continue;
            };
            for session_index in 0..session_count {
                let Ok(control) = sessions.GetSession(session_index) else {
                    continue;
                };
                let Ok(control2): Result<IAudioSessionControl2, _> = control.cast() else {
                    continue;
                };
                let Ok(pid) = control2.GetProcessId() else {
                    continue;
                };
                let state = control.GetState().ok().map(|s| s.0 as u32).unwrap_or(0);
                let active = state == AudioSessionStateActive.0 as u32;
                let peak = control
                    .cast::<IAudioMeterInformation>()
                    .ok()
                    .and_then(|m| m.GetPeakValue().ok())
                    .unwrap_or(0.0);
                let display = take_pwstr(control.GetDisplayName().ok());
                let instance = take_pwstr(control2.GetSessionInstanceIdentifier().ok());
                out.push(SessionInfo {
                    pid,
                    device_id: device_id.clone(),
                    instance,
                    display,
                    active,
                    state,
                    peak,
                });
            }
        }
    }
    out
}

pub fn set_session_mute(pid: u32, mute: bool) -> Result<usize, String> {
    use windows::Win32::Media::Audio::{
        eRender, IAudioSessionControl2, IAudioSessionManager2, IMMDeviceEnumerator,
        ISimpleAudioVolume, MMDeviceEnumerator, DEVICE_STATE_ACTIVE,
    };
    use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};
    let mut matched = 0usize;
    let mut errors = Vec::new();
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .map_err(|err| err.to_string())?;
        let devices = enumerator
            .EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)
            .map_err(|err| err.to_string())?;
        let count = devices.GetCount().map_err(|err| err.to_string())?;
        for index in 0..count {
            let device = match devices.Item(index) {
                Ok(device) => device,
                Err(err) => {
                    errors.push(err.to_string());
                    continue;
                }
            };
            let device_id = take_pwstr(device.GetId().ok());
            let manager: IAudioSessionManager2 = match device.Activate(CLSCTX_ALL, None) {
                Ok(manager) => manager,
                Err(err) => {
                    errors.push(err.to_string());
                    continue;
                }
            };
            let sessions = match manager.GetSessionEnumerator() {
                Ok(sessions) => sessions,
                Err(err) => {
                    errors.push(err.to_string());
                    continue;
                }
            };
            let session_count = match sessions.GetCount() {
                Ok(count) => count,
                Err(err) => {
                    errors.push(err.to_string());
                    continue;
                }
            };
            for session_index in 0..session_count {
                let control = match sessions.GetSession(session_index) {
                    Ok(control) => control,
                    Err(_) => continue,
                };
                let control2: IAudioSessionControl2 = match control.cast() {
                    Ok(control) => control,
                    Err(_) => continue,
                };
                if control2.GetProcessId().unwrap_or(0) != pid {
                    continue;
                }
                let volume: ISimpleAudioVolume = match control.cast() {
                    Ok(volume) => volume,
                    Err(_) => continue,
                };
                // Never change the app's volume. SSSS only owns mute state.
                if let Err(err) = volume.SetMute(mute, std::ptr::null()) {
                    errors.push(format!("{device_id}: {err}"));
                    continue;
                }
                match volume.GetMute() {
                    Ok(actual) if actual.as_bool() == mute => matched += 1,
                    Ok(actual) => errors.push(format!(
                        "{device_id}: mute is {}, expected {mute}",
                        actual.as_bool()
                    )),
                    Err(err) => errors.push(format!("{device_id}: {err}")),
                }
            }
        }
    }
    if errors.is_empty() {
        Ok(matched)
    } else {
        Err(format!(
            "{}; changed {matched} session(s)",
            errors.join("; ")
        ))
    }
}

fn take_pwstr(value: Option<windows::core::PWSTR>) -> String {
    use windows::Win32::System::Com::CoTaskMemFree;
    let Some(value) = value else {
        return String::new();
    };
    if value.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    unsafe {
        while *value.0.add(len) != 0 {
            len += 1;
        }
        let text = String::from_utf16_lossy(std::slice::from_raw_parts(value.0, len));
        CoTaskMemFree(Some(value.0 as *const core::ffi::c_void));
        text
    }
}

/// Point `pid` at a render endpoint, or clear the override when `mmdevice_id` is `None`.
pub fn set_process_render_device(pid: u32, mmdevice_id: Option<&str>) -> Result<(), String> {
    let wrapped = mmdevice_id.map(wrap_render_device_id);
    unsafe { set_inner(pid, wrapped.as_deref()) }
}

unsafe fn set_inner(pid: u32, wrapped: Option<&str>) -> Result<(), String> {
    let factory = activate_factory()?;
    let result = (|| {
        // Keep the HSTRING alive for the calls. A null handle clears the override.
        let hstring = wrapped.map(HSTRING::from);
        let pointer = hstring
            .as_ref()
            .map(hstring_abi)
            .unwrap_or(std::ptr::null_mut());
        let mut first_error = None;
        for role in ROLES {
            let hr = call_set(factory, pid, role, pointer);
            // No live session yet. The setting is still stored for next time.
            // 0x80070057: the process has already exited. Nothing to clear.
            let gone = hr == E_INVALIDARG && wrapped.is_none();
            if hr < 0 && !gone {
                first_error.get_or_insert(hr);
            }
        }
        match first_error {
            Some(hr) => Err(format!("per-app device change failed ({hr:#x})")),
            None => Ok(()),
        }
    })();
    release(factory);
    result
}

const E_INVALIDARG: i32 = 0x8007_0057u32 as i32;

unsafe fn activate_factory() -> Result<*mut c_void, String> {
    let class = HSTRING::from(POLICY_CLASS);
    let class_abi = hstring_abi(&class);
    let mut last = "the per-app audio policy class is not available".to_string();
    for iid in [POLICY_IID_CURRENT, POLICY_IID_DOWNLEVEL] {
        let guid = parse_guid(iid)?;
        let mut factory = std::ptr::null_mut();
        let hr = RoGetActivationFactory(class_abi, &guid, &mut factory);
        if hr >= 0 && !factory.is_null() {
            return Ok(factory);
        }
        last = format!("per-app policy activation failed ({hr:#x})");
    }
    Err(last)
}

fn hstring_abi(value: &HSTRING) -> *mut c_void {
    // HSTRING is a pointer-sized handle. The COM method wants that handle.
    unsafe { std::mem::transmute_copy(value) }
}

unsafe fn call_set(factory: *mut c_void, pid: u32, role: i32, device: *mut c_void) -> i32 {
    let vtable = *(factory as *mut *mut usize);
    let slot = *vtable.add(POLICY_SET_SLOT);
    let function: SetEndpoint = std::mem::transmute(slot);
    function(factory, pid, E_RENDER, role, device)
}

unsafe fn release(factory: *mut c_void) {
    if factory.is_null() {
        return;
    }
    type Release = unsafe extern "system" fn(*mut c_void) -> u32;
    let vtable = *(factory as *mut *mut usize);
    let function: Release = std::mem::transmute(*vtable.add(2));
    function(factory);
}

/// `IPolicyConfig::SetDefaultEndpoint` slot: 3 `IUnknown` methods, then 10
/// format/property methods, then this one.
const SET_DEFAULT_SLOT: usize = 13;
const POLICY_CONFIG_CLSID: &str = "870af99c-171d-4f9e-af0d-e63df40c2bc9";
const POLICY_CONFIG_IIDS: [&str; 2] = [
    "f8679f50-850a-41cf-9c72-430f290290c8",
    "ca286fc3-91fd-42c3-8e9b-caafa66242e3",
];

type SetDefaultFn = unsafe extern "system" fn(*mut c_void, *const u16, i32) -> i32;

#[link(name = "ole32")]
extern "system" {
    fn CoCreateInstance(
        rclsid: *const GUID,
        outer: *mut c_void,
        context: u32,
        iid: *const GUID,
        out: *mut *mut c_void,
    ) -> i32;
}

/// Point a Windows role at an existing endpoint. `role` is 0 console, 1 multimedia, 2 communications.
pub fn set_default_endpoint(device_id: &str, role: i32) -> Result<(), String> {
    if device_id.is_empty() {
        return Err("no device to set as the default".into());
    }
    unsafe {
        let policy = open_policy_config()?;
        let wide: Vec<u16> = device_id.encode_utf16().chain(std::iter::once(0)).collect();
        let hr = call_set_default(policy, wide.as_ptr(), role);
        release(policy);
        if hr < 0 {
            Err(format!("could not set the Windows default ({hr:#x})"))
        } else {
            Ok(())
        }
    }
}

unsafe fn open_policy_config() -> Result<*mut c_void, String> {
    let clsid = parse_guid(POLICY_CONFIG_CLSID)?;
    let mut last = "the Windows default-device control is not available".to_string();
    for iid_text in POLICY_CONFIG_IIDS {
        let iid = parse_guid(iid_text)?;
        let mut policy = std::ptr::null_mut();
        // CLSCTX_ALL
        let hr = CoCreateInstance(&clsid, std::ptr::null_mut(), 23, &iid, &mut policy);
        if hr >= 0 && !policy.is_null() {
            return Ok(policy);
        }
        last = format!("could not open the Windows default-device control ({hr:#x})");
    }
    Err(last)
}

unsafe fn call_set_default(policy: *mut c_void, device: *const u16, role: i32) -> i32 {
    let vtable = *(policy as *mut *mut usize);
    let function: SetDefaultFn = std::mem::transmute(*vtable.add(SET_DEFAULT_SLOT));
    function(policy, device, role)
}

fn parse_guid(text: &str) -> Result<GUID, String> {
    let hex: String = text.chars().filter(|ch| ch.is_ascii_hexdigit()).collect();
    if hex.len() != 32 {
        return Err(format!("bad interface id {text}"));
    }
    let bytes = (0..16)
        .map(|index| u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| err.to_string())?;
    // GUID text is mixed-endian: the first three fields are little-endian.
    Ok(GUID {
        data1: u32::from_str_radix(&hex[0..8], 16).map_err(|err| err.to_string())?,
        data2: u16::from_str_radix(&hex[8..12], 16).map_err(|err| err.to_string())?,
        data3: u16::from_str_radix(&hex[12..16], 16).map_err(|err| err.to_string())?,
        data4: [
            bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
        ],
    })
}

/// Ensure an endpoint is unmuted and at 100% volume. Used for the silent/park sink.
#[allow(dead_code)]
pub fn ensure_endpoint_unmuted_100(device_id: &str) -> Result<(), String> {
    unsafe {
        use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
        use windows::Win32::Media::Audio::{eRender, IMMDeviceEnumerator, MMDeviceEnumerator, DEVICE_STATE_ACTIVE};
        use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};
        let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .map_err(|e| e.to_string())?;
        let collection = enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)
            .map_err(|e| e.to_string())?;
        let count = collection.GetCount().map_err(|e| e.to_string())?;
        for i in 0..count {
            let device = collection.Item(i).map_err(|e| e.to_string())?;
            let id = device.GetId().map_err(|e| e.to_string())?;
            let id = id.to_string().unwrap_or_default();
            if id != device_id { continue; }
            let endpoint: IAudioEndpointVolume = device.Activate(CLSCTX_ALL, None)
                .map_err(|e| e.to_string())?;
            let _ = endpoint.SetMute(false, std::ptr::null());
            let _ = endpoint.SetMasterVolumeLevelScalar(1.0, std::ptr::null());
            return Ok(());
        }
        Err("endpoint not found".to_string())
    }
}
