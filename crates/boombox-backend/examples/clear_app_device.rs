//! Removes the per-app default playback device from running programs:
//! `clear_app_device <pid> [<pid> ...]`. Windows keeps such a device per
//! program (see docs/WINDOWS-AUDIO.md); this makes them follow the Windows
//! default again.

fn main() {
    #[cfg(windows)]
    {
        let _ = wasapi::initialize_mta();
        for arg in std::env::args().skip(1) {
            let Ok(pid) = arg.parse::<u32>() else {
                eprintln!("not a process id: {arg}");
                continue;
            };
            match boombox_backend::clear_app_device(pid) {
                Ok(()) => println!("{pid}: cleared"),
                Err(err) => println!("{pid}: {err}"),
            }
        }
    }
}