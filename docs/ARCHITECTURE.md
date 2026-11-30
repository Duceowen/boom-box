# Architecture

Boom-Box is one process. The window and the mixer share memory. There is no daemon, no socket, and no network.

```
window  --mutex + a small command channel-->  control thread (device list, move an app)
                                    \-------->  mixer thread (volume, EQ, voice, mix)
capture threads (one per channel, plus the microphone) --lock-free rings--> mixer thread
mixer thread --> headphones, capture mix, virtual microphone
```

The rings are single-producer queues (`rtrb`). The mixer copies a `DspParams` value at the start of each block. That value is plain numbers and fixed-size arrays, so the copy does not allocate. Sliders in the window replace the whole value under a mutex that is held only for the copy.

## Crates

`boombox-dsp` is numbers in, numbers out. It does not open a sound card, which is why its tests run anywhere.

- Biquads follow Robert Bristow-Johnson's Audio EQ Cookbook. Coefficients are designed in `f64` and stored as `f32`. Each band is a peak, a shelf, or a pass filter. A channel equalizer is ten of those, run separately on left and right so the stereo image does not wander.
- The gate and the compressor are envelope followers. The gate opens above a threshold and closes a few decibels below it, so it does not chatter. The compressor uses the usual ratio formula: above the threshold, output grows by `1/ratio` for each extra decibel of input.
- Voice cleaning is a separate module. See below.

`boombox-config` is the JSON file. Writes go to a temporary file in the same directory and then replace the real file, so a crash mid-save does not leave half a file. A missing file means "use the defaults". A file that exists but is not valid JSON is an error, and Boom-Box will not overwrite it on the next save. Out-of-range numbers are clamped when the file is read. A short `bands` list replaces the first bands and leaves the rest of the flat set in place, so a hand edit does not have to repeat all ten.

`boombox-engine` is the mixer and the routing table.

- Four stereo inputs, a mono microphone (the two mic channels are averaged), a headphone bus, a capture-mix bus, and a microphone output.
- Headphone gain is channel volume × mute × master, and for Game and Chat also × the balance. The capture mix uses the same volume and mute, and ignores the balance unless the setting says otherwise. It also ignores the headphone master, so turning your headphones down does not turn a capture down.
- Balance: `-1` is all game, `+1` is all chat, `0` leaves both alone.
- Routing is a pure function. A remembered pin wins. If there is no pin and "send new apps to Game" is on, the app is moved to Game. Boom-Box's own streams are never moved, which is what stops the mix from feeding back into itself. A pin of "Direct" uses the real output, and is refused if that output is one of Boom-Box's own devices.

`boombox-backend` is the only crate that knows about an operating system.

`boombox-app` is the window. It does not do math beyond drawing the equalizer curve, which calls the same `response_db` the filters use.

## Linux backend

PipeWire is the audio server. Boom-Box speaks the Pulse protocol that PipeWire ships (`pipewire-pulse`). That protocol can create a null sink, move one program's stream onto it, and record the sink's monitor. Those are the three operations the product needs. A later version can be a native PipeWire filter node and drop the extra hop; the mixer function would stay.

On start, Boom-Box loads:

| Device | Role |
| --- | --- |
| `boombox_game`, `boombox_chat`, `boombox_media`, `boombox_aux` | Programs play here. Each monitor is also a raw feed a capture tool can record. |
| `boombox_*_feed` | A renamed source for that monitor, so the picker does not only say "monitor of". |
| `boombox_stream` / `boombox_stream_mix` | The processed mix, for a capture tool that wants one bus. |
| `boombox_mic` / `boombox_microphone` | We play the cleaned microphone into the sink. Other programs record the source. |

If a friendlier remap fails, the `.monitor` source still exists. Boom-Box unloads its own modules on exit, and on the next start if a previous process left them behind.

New programs are sent to Game by making Game the default sink, and the previous default is restored on exit. Boom-Box's own playback streams name their device explicitly, so they do not follow that default and loop.

Capture and playback run at 48 kHz, stereo, 32-bit float, in blocks of 256 frames (a little over 5 ms). PipeWire resamples if the hardware is at another rate. A full channel of underrun becomes silence for that block rather than a wait, so one stuck recorder cannot stall the headphones forever.

## Windows backend

Boom-Box does not ship a driver. The Windows build captures each managed program with the per-process loopback API, runs the same `Mixer::process`, and writes the headphone mix to the render device the user picked (or the default one). A second render stream can play the cleaned microphone into a playback device the user already installed, which is how another program gets a virtual microphone.

Per-app device assignment uses the undocumented policy class Windows already uses for that job. It can only point at an endpoint that exists. Mute of the program's own session uses the same per-app mute as the system volume mixer, and Boom-Box undoes that mute on exit. The routing decisions that do not need Windows (`channel_for`, the device-id wrap, cable-name detection) live in `winplan` and are tested on every platform. The full account, including what still needs an endpoint, is [WINDOWS-AUDIO.md](WINDOWS-AUDIO.md).

This path has been cross-compiled. It has not been run on a Windows machine in this repository's tests.

## Voice chain

Order on the microphone, after the mono sum:

1. Voice cleaner (off, light, strong, or isolate)
2. Noise gate
3. Compressor
4. Equalizer
5. Volume

The cleaner always returns as many samples as it was given. The first frame is silence while the buffer fills; after that the delay is constant.

| Mode | Implementation | Frame | Algorithmic delay | Notes |
| --- | --- | --- | --- | --- |
| Light | `nnnoiseless` (RNNoise, BSD-3-Clause) | 480 samples, 10 ms, 48 kHz | about 20 ms including our buffer | Input is scaled to 16-bit range, which is what this model expects. A debug build processes 1 second of audio in under 1 second; release is faster. Good at steady noise. Other speech is kept, because the model thinks speech is the signal. |
| Strong | `dfn3_rs` (DeepFilterNet3, weights embedded, MIT OR Apache-2.0) | 480 samples, 48 kHz | about 40 ms (the model's 30 ms lookahead plus our buffer) | Allocation-free after construction. Strength maps to the model's attenuation limit, up to 60 dB. Better on non-stationary noise: television, dishes, a noisy room. |
| Isolate | `hush-vani` (Hush, a DeepFilterNet3 derivative aimed at background speech, Apache-2.0, weights embedded) | 160 samples at 16 kHz | about 20 ms | We average each three 48 kHz samples into one, run the model, and hold each result for three samples on the way back. This is the mode that also turns down quieter voices. It is not a speaker identity check. A voice as loud as yours on the same microphone is still there. The streaming step allocates; it is acceptable for one microphone, and it is the piece to make allocation-free if the CPU profile asks for it. |

Models are built the first time that mode is selected, not at every test, so the light path stays cheap. Construction of the heavy models is the one hitch; after that the strong model does not allocate.

GPU acceleration is not wired up. The strong and isolate models are CPU kernels. A GPU path can be a later mode behind the same `VoiceMode` enum.

## Window

egui draws the controls. Themes are JSON files of design tokens (`bg`, `accent`, `game`, …) plus an `egg` object: how many clicks, a caption key, a motion (`float`, `hop`, `sway`, `pulse`), and a few shapes (`circle`, `round`, `leaf`) colored by token name. The window applies the tokens to egui and paints the channel faders itself, so a recolor does not require a code change. A new motion or shape does.

Strings are JSON catalogs. `en` is complete. Other catalogs must contain every English key; a test fails otherwise. Missing keys at runtime fall back to English. `_meta` is not a string and is ignored by the loader. Non-English files carry `_meta.review` until a person who speaks that language signs off. Rules for what may appear in a theme or a translation are in [CONTENT_GUIDELINES.md](CONTENT_GUIDELINES.md).

## Settings

`Config` is the file. `DspParams` is the copy the audio thread reads. Pins, device names, the theme id, and the locale stay in `Config` because they are strings; the audio thread does not need them.

An empty locale means "follow the system". The mapping is deliberate: `zh-TW` and `zh-HK` stay on English, and `fr-FR` stays on English, because we only have `zh-CN` and `fr-CH` and we will not pretend those are the same.

## What is not here yet

- A native PipeWire filter node (lower latency, one less copy).
- Per-channel processed outputs in addition to the raw feeds. The capture mix is post-EQ. Each channel feed is the audio that entered that channel, before the equalizer. Capture tools that want one channel after EQ can be a follow-up.
- A system tray icon. Login autostart opens the window. A tray would pull in another platform toolkit; it is the next interface piece, not a mixer piece.
- Irish and Scottish Gaelic catalogs.
- Four Windows outputs other programs can select, and a capture endpoint Boom-Box creates itself. The user-mode mixer plays to a real device. A device that did not already exist still needs a driver. See [WINDOWS-AUDIO.md](WINDOWS-AUDIO.md).
- A neural model that separates one enrolled voice from another person talking at the same level. That is a different kind of model, and it has to be designed so it does not fail people by pitch or accent. Isolate is the near-field behavior we will ship until that exists.

## Packaging

`packaging/linux/tarball.sh` produces a `.tar.gz` with the release binary, a desktop entry, and the readme. A Windows zip can ship the executable on its own: the mixer runs in user mode and does not include a driver. No store integration. The program is GPL-3.0-or-later; third-party terms are in [THIRD_PARTY.md](../THIRD_PARTY.md).
