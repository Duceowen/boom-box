//! Attaching and detaching the cards with usbip-win2's command-line tool.
//!
//! usbip-win2 keeps retrying an attached device whose server goes away, so
//! the devices come back by themselves if Boom-Box restarts. That also means
//! they must be detached on purpose when Boom-Box turns them off.

use std::path::PathBuf;
use std::process::Command;

/// usbip-win2's `usbip.exe`, if it is installed.
pub fn usbip_exe() -> Option<PathBuf> {
    let mut places = Vec::new();
    for var in ["ProgramW6432", "ProgramFiles"] {
        if let Some(dir) = std::env::var_os(var) {
            places.push(PathBuf::from(dir).join("USBip").join("usbip.exe"));
        }
    }
    places.into_iter().find(|path| path.is_file())
}

fn run(exe: &PathBuf, args: &[&str]) -> Result<String, String> {
    let mut command = Command::new(exe);
    command.args(args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let output = command
        .output()
        .map_err(|err| format!("could not run usbip: {err}"))?;
    let text = String::from_utf8_lossy(&output.stdout).to_string()
        + &String::from_utf8_lossy(&output.stderr);
    if output.status.success() {
        Ok(text)
    } else {
        Err(text.trim().to_string())
    }
}

/// Attach the card on `bus_id` from our server on 127.0.0.1:`port`.
pub fn attach(port: u16, bus_id: &str) -> Result<(), String> {
    let exe = usbip_exe().ok_or("usbip-win2 is not installed")?;
    // --tcp-port is a global option: it goes before the subcommand.
    run(
        &exe,
        &[
            "--tcp-port",
            &port.to_string(),
            "attach",
            "-r",
            "127.0.0.1",
            "-b",
            bus_id,
        ],
    )
    .map(|_| ())
}

/// The bus ids of our cards that are attached now, with their usbip ports.
pub fn attached(port: u16) -> Vec<(String, String)> {
    let Some(exe) = usbip_exe() else {
        return Vec::new();
    };
    let Ok(text) = run(&exe, &["port"]) else {
        return Vec::new();
    };
    parse_ports(&text, port)
}

/// From `usbip port`: "Port 01: ..." followed by
/// "-> usbip://127.0.0.1:3240/1-5". Returns (usbip port, bus id).
pub fn parse_ports(text: &str, port: u16) -> Vec<(String, String)> {
    let ours = format!("usbip://127.0.0.1:{port}/");
    let mut current: Option<String> = None;
    let mut found = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("Port ") {
            current = rest.split(':').next().map(|n| n.trim().to_string());
        } else if let Some(bus) = line.strip_prefix("-> ").and_then(|l| l.strip_prefix(&ours)) {
            if let Some(number) = current.take() {
                found.push((number, bus.trim().to_string()));
            }
        }
    }
    found
}

/// Detach every card of ours.
pub fn detach_all(port: u16) {
    let Some(exe) = usbip_exe() else { return };
    for (number, _) in attached(port) {
        let _ = run(&exe, &["detach", "-p", &number]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_our_ports_are_found() {
        let text = "Imported USB devices\n====================\n\
            Port 01: device in use at Full Speed(12Mbps)\n         Generic : pid.codes Test PID (1209:0005)\n\
            \x20          -> usbip://127.0.0.1:3240/1-5\n           -> remote bus/dev: 001/006\n\
            Port 02: device in use at High Speed(480Mbps)\n           -> usbip://192.168.1.9:3240/2-1\n\
            Port 03: device in use at Full Speed(12Mbps)\n           -> usbip://127.0.0.1:3240/1-1\n";
        assert_eq!(
            parse_ports(text, 3240),
            vec![
                ("01".to_string(), "1-5".to_string()),
                ("03".to_string(), "1-1".to_string())
            ]
        );
        assert!(parse_ports(text, 4000).is_empty());
    }
}
