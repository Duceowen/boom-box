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
- Headphone gain is channel volume × mute × master, and for Game and Chat also × the balance. The capture mix (Streamer Mode's stream mix) has its own levels: each channel's stream fader × the stream master, and 0 for a channel left off the stream (by default only Game is on). Mute takes a channel off both. It ignores the balance unless the setting says otherwise, and ignores the headphone master, so turning your headphones down does not turn a capture down. The cleaned microphone is added at its own stream level when it is on the stream. On Windows the mix is played to the device picked under Settings → Stream mix, never the headphones, the mic cable or the "Move apps to" device.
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

Per-app device assignment uses the undocumented policy class Windows already uses for that job. It can only point at an endpoint that exists. It is sent only when a process's target changes, because every call restarts that program's stream. Mute of the program's own session uses the same per-app mute as the system volume mixer, and it is used only when no "Move apps to" device is set. Boom-Box undoes both on exit, and on the next start after a crash. The routing decisions that do not need Windows (`channel_for`, the device-id wrap, cable-name detection) live in `winplan` and are tested on every platform. The full account, including what still needs an endpoint, is [WINDOWS-AUDIO.md](WINDOWS-AUDIO.md).

This path runs on Windows 11 (build 26300) with an Astro A50 X, a VB-Audio cable for the microphone, and Voicemeeter Input as the "Move apps to" device. The automated tests exercise only the parts that do not need Windows.

## Voice chain

Order on the microphone, after the mono sum:

1. Bass cut, input gain, and (with a model on) a slow pre-gain for a quiet mic
2. Noise model: none, RNNoise (Microphone with noise reduction), or DeepFilterNet3 (My voice)
3. My voice gate: Voice Lock, level check, voiceprint fallback (My voice only)
4. Noise gate
5. Compressor
6. Equalizer
7. Volume

The noise model always returns as many samples as it was given. The first frame is silence while the buffer fills; after that the delay is constant.

| Mode | Implementation | Frame | Algorithmic delay | Notes |
| --- | --- | --- | --- | --- |
| Microphone | none, or `nnnoiseless` (RNNoise, BSD-3-Clause) | 480 samples, 10 ms, 48 kHz | none, or about 20 ms including our buffer | Input is scaled to 16-bit range, which is what RNNoise expects. Good at steady noise. Other speech is kept, because the model thinks speech is the signal. |
| My voice | `dfn3_rs` (DeepFilterNet3, weights embedded, MIT OR Apache-2.0), then the voiceprint check | 480 samples, 48 kHz | about 40 ms (the model's 30 ms lookahead plus our buffer); the check adds none | Allocation-free after construction. Strength maps to the model's attenuation limit, up to 60 dB, and to how far the check turns another voice down. |

The My voice gate (`speaker.rs`, `voxlock.rs`) never delays audio: it is one smoothed gain on the cleaned 48 kHz voice (5 ms attack, 25 ms release), set every 10 ms. Three inputs decide it:

- Voice Lock (main). A 16 kHz copy of the cleaned mic (48-tap FIR decimator) goes through a lock-free ring to a worker thread running VoxLock (`chunk_int8.onnx`, 40 ms runs) with three seconds of your enrolled voice. The model's output lines up with its input, so the worker compares their energy over the last 30 ms: about 0 dB kept is you (confidence 1), 3 dB or more removed is someone else (0). The gain is `floor × (1 − confidence)` in dB. After a "someone else" frame the gate stays down for 150 ms unless three frames in a row are clearly you. A new stretch of sound (after 250 ms of quiet) passes until Voice Lock has judged 30 ms of it. The worker publishes how far it has got; if it is more than 300 ms behind, the gate uses the voiceprint check and logs it at most once a minute. With 0.5 s of backlog the worker drops old audio and restarts. Measured cost: about 15% of one desktop core; the model needs roughly 200 ms of a new voice before it turns it down.
- Level check (instant). Enrollment stores your median speaking level and spectral tilt (below 400 Hz against above 2.5 kHz). A burst whose first 30 ms stay 18 dB under your level and no bassier than you is treated as someone farther away and turned down at once, until it gets within 10 dB of your level and Voice Lock (or the voiceprint) agrees it is you. In practice the noise model already removes most voices that quiet.
- Voiceprint check (fallback): described below. It decides when Voice Lock is loading, missing or behind, and for profiles saved before Voice Lock (256 numbers only).

The saved profile is the 256-number voiceprint, then `[2.0, level dB, tilt dB, 0]`, then 48,000 samples of reference voice. `crates/boombox-engine/examples/my_voice_check.rs` plays a two-talker scene through two mixers side by side, so the gate can be compared with the noise model alone.

The voiceprint check never delays audio either. The audio thread averages the cleaned mic down to 16 kHz and pushes it into a lock-free queue. A worker thread keeps the last half second, and ten times a second runs the WeSpeaker ResNet34 model on it and compares the result with the enrolled voiceprint. The mic starts open. Each decision uses the average of the last five scores, because half-second windows score noisily. The mic fades down over 30 ms after two averages in a row fall below the close level (0.29 × the threshold, 0.12 at the default 0.42). An average at or above the open level (0.52 × the threshold, 0.22 at the default) opens it again in 5 ms. Between the two the state is kept, so it does not flutter. Eight too-little-speech checks in a row (0.8 s) count as a real pause: the mic opens and the next voice is judged afresh. A gap between words does not reset anything. When someone else starts talking after a pause, about the first half second of them gets through. That is the price of not holding your own voice back. Tuned on recorded headset speech against three synthetic stand-in voices: the owner was never muted, the other voices were muted at least 90% of the time they spoke, and the owner was heard again within 0.5 s of answering.

`cargo run --release -p boombox-engine --example mic_delay` measures the delay of each mode through the real mixer.

Models are built the first time a mode needs them. GPU acceleration is not wired up.

## Headphone chain

`headphone.rs` runs on the headphone bus only, after the channels are mixed. The capture mix and the microphone output skip it.

1. Headset correction: a preamp and peaking/shelf filters from a published AutoEq result (Astro A50 X: −4.5 dB and nine filters; see THIRD_PARTY.md). Off by default.
2. Fuller bass at low volume: a 100 Hz low shelf worth a quarter of the master fader's cut in dB, up to 4 dB. Nothing at full volume.
3. Bass control: a Linkwitz-Riley split at 120 Hz (two Butterworth stages each side) and a compressor on the low band only; the high band passes untouched and the two are summed back. Controlled: −14 dBFS, 3:1, at most 8 dB. Tight: −20 dBFS, 4:1, at most 12 dB. Attack 10 ms, release 150 ms.
4. Crossfeed: the difference between the sides, low-passed at 700 Hz, is fed across. Mono content is left exactly as it is. Light, Medium and Strong are −9, −6 and −4 dB.
5. The mixer's makeup gain, then a look-ahead peak limiter: 72 samples (1.5 ms) of delay, the needed gain held over that window, an 80 ms release, and a moving average so the gain changes smoothly. The soft limiter after it only catches what is left.

The limiter is the only stage that adds delay. Its 1.5 ms is the headphone path's only latency increase.

## Windows clock matching

Each captured app and the microphone arrive through a `ClockBuffer` (`winplan.rs`), read in 480-frame blocks when the headphones ask. It plays slightly faster or slower to stay in step with the headphones. It smooths the cushion level over about a quarter second and corrects with two parts, a quick one and a slowly learned steady offset. Apps may be corrected by up to 2%, the microphone by 0.5%. Nothing is learned while the cushion is refilling after a gap. App audio starts with a 1680-frame cushion, counted before a read (25 ms left after it). It grows by 5 ms, up to 2640 frames, each time the app runs dry while playing. After a clean minute it shrinks by 5 ms toward 1200. If a gap follows a shrink within that minute, that size becomes the floor. The render-metrics log line shows each app as `pPID:q<queued>u<gaps>d<drops>s<speed %>t<cushion>`.

## Window

egui draws the controls. Themes are JSON files of design tokens (`bg`, `accent`, `game`, …) plus an `egg` object: how many clicks, a caption key, a motion (`float`, `hop`, `sway`, `pulse`), and a few shapes (`circle`, `round`, `leaf`) colored by token name. The window applies the tokens to egui and paints the channel faders itself, so a recolor does not require a code change. A new motion or shape does.

Strings are JSON catalogs. `en` is complete. Other catalogs must contain every English key; a test fails otherwise. Missing keys at runtime fall back to English. `_meta` is not a string and is ignored by the loader. Non-English files carry `_meta.review` until a person who speaks that language signs off. Rules for what may appear in a theme or a translation are in [CONTENT_GUIDELINES.md](CONTENT_GUIDELINES.md).

## Settings

`Config` is the file. `DspParams` is the copy the audio thread reads. Pins, device names, the theme id, and the locale stay in `Config` because they are strings; the audio thread does not need them.

An empty locale means "follow the system". The mapping is deliberate: `zh-TW` and `zh-HK` stay on English, and `fr-FR` stays on English, because we only have `zh-CN` and `fr-CH` and we will not pretend those are the same.

## What is not here yet

- A native PipeWire filter node (lower latency, one less copy).
- Per-channel processed outputs in addition to the raw feeds. The capture mix is post-EQ. Each channel feed is the audio that entered that channel, before the equalizer. Capture tools that want one channel after EQ can be a follow-up.
- Irish and Scottish Gaelic catalogs.
- Four Windows outputs other programs can select, and a capture endpoint Boom-Box creates itself. The user-mode mixer plays to a real device. A device that did not already exist still needs a driver. See [WINDOWS-AUDIO.md](WINDOWS-AUDIO.md).
- A neural model that separates one enrolled voice from another person talking at the same level. That is a different kind of model, and it has to be designed so it does not fail people by pitch or accent. Voice Lock is used only to decide, so My voice can only turn the whole mic down while someone else talks; it cannot keep you and remove them at the same moment (its extracted audio is 16 kHz and is never sent).

## Packaging

`packaging/linux/tarball.sh` produces a `.tar.gz` with the release binary, a desktop entry, and the readme. A Windows zip can ship the executable on its own: the mixer runs in user mode and does not include a driver. No store integration. The program is GPL-3.0-or-later; third-party terms are in [THIRD_PARTY.md](../THIRD_PARTY.md).
