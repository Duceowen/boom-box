# Boom-Box<img width="1520" height="1010" alt="image" src="https://github.com/user-attachments/assets/8a3770c1-2b87-41bd-8c1b-c742aa269bfe" />


Boom-Box (the program and binary are still named Boom-Box) is a small desktop mixer. It gives you four local channels — Game, Chat, Media, and Aux — each with its own volume and equalizer, plus a cleaned microphone other programs can select. It does not have an account, it does not phone home, and it does not load anything from the network after it is installed.

The program is licensed under the GNU General Public License, version 3 or any later version. See [LICENSE](LICENSE) and [THIRD_PARTY.md](THIRD_PARTY.md).

## What works today

On Linux, with PipeWire and its Pulse compatibility service:

- Virtual outputs for Game, Chat, Media, and Aux, plus a microphone and a capture mix.
- A list of programs that are playing audio, and a way to pin each one to a channel. The pin is remembered and applied again the next time that program shows up.
- Per-channel volume, mute, and a 10-band parametric equalizer with presets.
- A balance slider between Game and Chat. At the middle both are full. Toward Game, Chat gets quieter, and the other way around. Media and Aux stay put. By default the balance does not affect the capture mix.
- Output and microphone pickers.
- A microphone chain: a local voice cleaner, a noise gate, a compressor, and an equalizer. The cleaned signal is exposed as **Boom-Box Microphone**. The mixed channels are also exposed as **Boom-Box Stream Mix**, and each channel has a feed a capture tool can record on its own.
- Starts with Windows or at login, if you turn that on. It starts in the tray, without opening the window. Settings live in one JSON file.

On Windows the same window builds and the same settings file works. Boom-Box captures each managed program, runs the mixer, and plays the result to the headphones you select. It does not create new devices. A second, untreated copy of a program can still be heard unless you move it onto a silent playback device you installed yourself ("Move apps to"; Voicemeeter's input works) or mute it in the window. On some Windows builds muting also silences the copy Boom-Box captures, so moving is the reliable choice. A microphone other programs can select needs that same kind of cable. Details, including what was not run on a Windows machine here, are in [docs/WINDOWS-AUDIO.md](docs/WINDOWS-AUDIO.md).

## Voice cleaning

Two modes, both offline:

| Mode | What it does | Delay |
| --- | --- | --- |
| Microphone | Your microphone as it is. Optional light noise reduction (RNNoise, `nnnoiseless`) for fans, hiss and keyboards. | none, or about 20 ms with noise reduction |
| My voice | Removes room noise (DeepFilterNet3, `dfn3_rs`), then turns the mic down while a voice that is not yours is talking. | about 40 ms |

My voice needs about 12 seconds of enrollment (reading aloud). Your voice profile stays on this computer. It never holds your audio back: your voice plays at once at full 48 kHz quality, and a side check (Voice Lock, a speaker-extraction model run on a 16 kHz copy) turns the mic down while someone else is talking. In tests it turned another talker 20 dB down within about 0.3-0.4 s of them starting, and then kept them about 30 dB down. If Voice Lock is missing or falls behind, the older voiceprint check takes over. Someone talking at the same time as you can be turned down, but not removed completely. The mic panel shows a live Match bar and some Discord settings tips.

## Headphone sound

The headphone mix has its own short chain, under **Settings → Headphone sound**. Nothing in it adds reverb or echo.

- **Headset correction.** Evens out a headset's measured peaks and dips. The one profile so far is the Astro A50 X, from AutoEq's published measurement.
- **Bass.** Natural leaves it alone. Controlled (the default) and Tight turn down only the biggest low hits, so the bass keeps its body without booming.
- **Fuller bass at low volume.** As the master fader comes down, a little bass comes back, because ears hear less of it when it is quiet.
- **Crossfeed.** Lets a little of each side into the other at low frequencies, so hard-panned sound is less tiring. Anything already in the middle is left exactly as it is.

A look-ahead limiter at the end turns peaks down 1.5 ms before they arrive instead of clipping them. The stream mix and the virtual microphone do not go through this chain.

Strength is how deep the noise model is allowed to cut. To measure the delay of each mode through the real mixer:

```bash
cargo run --release -p boombox-engine --example mic_delay
```

See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for the chain.

## Themes and languages

Colors live in `assets/themes/*.json`. The window has a theme picker. The default is a charcoal base with a bright green action color and pastel channel colors. The other palettes are named for places and are only colors — see [docs/CONTENT_GUIDELINES.md](docs/CONTENT_GUIDELINES.md).

Click the mark in the corner a few times. Each theme has a small original drawing (a bird, a fruit, a cup of tea). The drawing is data in the theme file.

Languages live in `assets/locales/*.json`. English is the source. The other files are machine drafts and say so in `_meta` until a native speaker reviews them. The picker defaults to the system language when that language is one we ship. A Traditional Chinese or generic French system tag stays on English rather than being remapped.

## Install

### Windows

1. Download `Boom-Box-Setup-*.zip` from the [Releases](https://github.com/Duceowen/boom-box/releases) page and extract it.
2. Run **Install Boom-Box.cmd**. It installs for your user only (no administrator rights) and adds Start menu shortcuts. To run it without installing, use `boom-box-*-windows-x86_64.zip` and start `boom-box.exe` from the extracted folder.

What else you need:

- Windows 11, 64-bit. Windows 10 2004 or later should work, but has not been tested.
- For per-app channels: a silent virtual device for **Move apps to** (Settings), such as Voicemeeter Input from the free Voicemeeter. Without one, Windows plays each program twice, or Boom-Box has to mute it, which on current Windows 11 also silences it in Boom-Box.
- For the cleaned microphone in Discord, Teams and the like: the free VB-CABLE. Set **Virtual microphone** to CABLE Input in Boom-Box. With **Set as Windows default** on, CABLE Output becomes the Windows default microphone, so leave the other program's input and output on **Default**. A program whose output is set to your headset by name plays twice (an echo).
- The voiceprint model, ONNX Runtime and the C++ runtime DLLs are in the zip. Nothing else needs installing.

Settings are stored in `%APPDATA%\Boom-Box\config.json` and logs in `%LOCALAPPDATA%\Boom-Box\logs\boombox.log`.

### Linux

Build from source (see below). Settings are in `$XDG_CONFIG_HOME/boombox/config.json` and logs in `~/.local/state/boombox/boombox.log`.

## Run it

You need Rust (stable), PipeWire, and the Pulse client library.

```bash
sudo apt install pkg-config libpulse-dev pipewire pipewire-pulse \
  libxkbcommon-dev libx11-dev libxcb1-dev libegl1-mesa-dev libgl1-mesa-dev
cargo run -p boombox-app
```

`make test` runs the tests. `make run` starts the window.

On Linux, settings are `$XDG_CONFIG_HOME/boombox/config.json` (or `~/.config/boombox/config.json`) and the log is `~/.local/state/boombox/boombox.log`. On Windows, settings are `%APPDATA%\Boom-Box\config.json` and the log is `%LOCALAPPDATA%\Boom-Box\logs\boombox.log`. If `XDG_CONFIG_HOME` is set, that path wins on Windows too.

![The mixer, with a program pinned to Game](docs/images/mixer.png)

![Who cleans the microphone](docs/images/mic-choice.png)

![Steps when Boom-Box cleans the microphone](docs/images/mic-steps.png)

![The equalizer](docs/images/eq.png)

## Why this stack

The owner mostly writes Python. The audio path is Rust anyway, for a boring reason: a mixer that runs all day cannot pause for a garbage collector, and it should be one small process rather than a bundled browser.

- **Rust** for the mixer, the filters, and the voice models. The hot path does not allocate once it is running.
- **egui** for the window. It draws its own controls, so we do not ship a browser engine. The same code builds on Linux and Windows.
- **PipeWire through its Pulse compatibility API** for virtual devices and per-app routing. That is the supported way to do those two jobs. A native PipeWire filter node can replace the stream layer later; the mixer stays.

## Tests

```bash
cargo test --workspace
```

The equalizer tests check cookbook biquad magnitudes, including a real sine through the filter, and that the filters stay stable. Settings tests round-trip the JSON file, including a broken file (which must error instead of being overwritten) and a partial file. Routing tests check pins without a sound server. Voice tests check that the light cleaner lowers noise, keeps a harmonic, and runs faster than real time, and that the heavier models return finite audio.

Continuous integration runs that suite on Linux and Windows.

## Packaging

Not a store. A normal release archive is enough.

- Linux: `packaging/linux/tarball.sh` builds a release binary and packs it with the desktop file and this readme. Flatpak or AppImage can come later; the tarball is the first artifact.
- Windows: `packaging/windows/build-release.ps1` packs a release `boom-box.exe` with the voiceprint model, ONNX Runtime and the runtime DLLs it loads (`packaging/windows/runtime`), the installer scripts, the license and the third-party notice. It writes `Boom-Box-Setup-<version>.zip` (the zip the in-app update check offers), an identical portable zip, and `SHA256SUMS.txt`. Pushing a `v*` tag runs `.github/workflows/release.yml`, which builds on a Windows runner and publishes a GitHub release with those files and the notes in `docs/releases/<tag>.md`.

## License

GPL-3.0-or-later, not GPL-3.0-only.

The Free Software Foundation's advice for a new program is to offer version 3 or any later version. "Or later" does not relax today's terms: anyone who takes the code still has to follow GPL-3 until they choose a later version that the grant already allows. It avoids a relicensing campaign if a future GPL revision is the one a combined work needs.

GPL-3.0-only would also be legal here. It was not the better fit, because several dependencies are Apache-2.0 (a large part of the Rust stack). Apache-2.0 combines with GPL-3 and does not combine with GPL-2-only. Offering "or later" matches that floor and leaves room for a later GPL. It does not let anyone drop the copyleft under the terms that apply today.

`Cargo.toml` sets `license = "GPL-3.0-or-later"` and `publish = false`, so crates.io will not take the crates by accident. Third-party licenses are listed in [THIRD_PARTY.md](THIRD_PARTY.md).

## Open decisions

1. **Name.** The public name is Boom-Box. The binary, config folder, and Linux device names still say Boom-Box so existing installs keep working.
2. **Windows endpoints.** The user-mode mixer is the path we ship. A driver that creates devices other programs can select is not part of this release. The note in [docs/WINDOWS-AUDIO.md](docs/WINDOWS-AUDIO.md) is the record of why, and of what a later signed driver would still have to go through.

## Layout

```
crates/boombox-dsp       filters, dynamics, voice cleaners
crates/boombox-config    the JSON settings file
crates/boombox-engine    mixer and routing rules, no sound card
crates/boombox-backend   Linux PipeWire backend, Windows user-mode mixer
crates/boombox-app       the window, themes, and translations
assets/themes         color themes and corner drawings
assets/locales        UI strings
docs                  architecture, Windows notes, content rules
```

More of the design is in [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).
