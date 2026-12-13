# Boom-Box's own virtual devices (design, not built)

Status: proposal. Nothing here is implemented. No driver has been installed
and test-signing has not been turned on.

## Why

On Windows, Boom-Box borrows devices from other installs:

| Job | Today | Why it needs a device |
| --- | --- | --- |
| Somewhere silent to move apps to ("Move apps to") | Voicemeeter Input | Muting an app also kills its loopback on this Windows build, so apps are moved to a device nobody listens to instead. |
| Your cleaned voice for Discord and games | VB-CABLE (CABLE Input → CABLE Output) | Windows has no way for a normal program to create a microphone. |
| The stream mix for OBS | A spare cable (new in Streamer Mode) | Same: OBS can only capture a device or an app. |

Each one is a separate install, a reboot, and a setup step people get wrong
(see the Discord echo and silent "Default" mic earlier). The goal is for
Boom-Box to ship its own devices.

## The hard fact: a device needs a driver

Windows only shows a playback or recording device if a kernel driver
creates it. No user-mode API can add one. Every product that does this
(VB-CABLE, Voicemeeter, SteelSeries Sonar, Elgato Wave Link) ships a signed
audio driver.

Microsoft's starting points:

- The ACX (Audio Class Extensions, KMDF) sample, the current model for new
  audio drivers.
- SysVAD, the older WDM/PortCls virtual audio sample.

Rust: Microsoft's `windows-drivers-rs` builds working WDM, KMDF and UMDF
drivers in Rust, but still with a lot of `unsafe`, and it has no ACX
bindings. Those would have to be generated from the WDK headers ourselves.

## A way around signing: pretend to be a USB sound card

Windows already ships a Microsoft-signed driver for USB sound cards
(USB Audio Class 2). If Windows believes a USB sound card is plugged in, it
creates the playback and recording devices itself, with its own signed
driver.

USB/IP lets a program on the same PC act as a USB device. `usbip-win2` is a
free, open-source USB/IP client for Windows whose x64 drivers are signed by
Microsoft (attestation, and WHLK-certified in recent releases), so no test
mode is needed. The open-source "Virtual Cables" project uses exactly this
trick to make its cables without a driver of its own.

For Boom-Box this means:

- Boom-Box (Rust, user mode) runs a small USB/IP server that describes a
  USB sound card with the endpoints we want: Game, Chat, Media, Aux and a
  silent park output, plus Mic and Stream inputs.
- `usbip-win2` attaches it. Windows' own USB audio driver creates the
  devices. No kernel code of ours, no signing fee.
- The user installs `usbip-win2` once instead of VB-CABLE and Voicemeeter.

Unknowns to test in a small prototype first: latency (USB audio runs in
1 ms packets over a local socket), how stable the clocks are over hours,
and how Windows names the endpoints.

### Prototype status (2026-12-13): it works

`crates/boombox-vdev` is a working USB/IP sound card. With usbip-win2
0.9.8.1 attached, Windows loads its own `wdma_usb.inf` driver and creates
"Speakers (Boom-Box Prototype)" and "Line (Boom-Box Prototype)". A 1 kHz
tone played into the speaker comes back out of the line input intact:

| | Sent | Came back |
| --- | --- | --- |
| Length | 2.00 s | 2.00 s |
| Level | -15.1 dBFS RMS | -15.1 dBFS RMS |
| Pitch | 1000 Hz | 999 Hz |
| Dropouts | | 0 |
| Delay | | about 41 ms |

What it took, found with a Windows USB trace (USBHUB3 + UCX providers):

- **The recording side must not be a "Microphone".** Described as a
  microphone (terminal type 0x0201), Windows ran its voice processing on
  it, which turned the tone into quiet noise. As a line input (0x0603) the
  audio passes untouched. Boom-Box does its own voice processing anyway.
- **Playback requests are paced in real time** and completed 8 ms before
  their audio runs out, so Windows always has the next one ready.
  Completing them at once let Windows send faster than real time.
- **The "reset pipe" requests are harmless.** Windows' USB audio driver
  sends one about every 32 ms on this build. The A50 X gets them too,
  even when nothing else is happening.

### The full set (2026-12-13)

`boombox-vdev` now offers seven cards, one USB device each on bus ids
1-1 to 1-7, so Windows names each after its product string:

| Bus id | Windows shows | Kind |
| --- | --- | --- |
| 1-1 | Speakers (Boom-Box Game) | playback |
| 1-2 | Speakers (Boom-Box Chat) | playback |
| 1-3 | Speakers (Boom-Box Media) | playback |
| 1-4 | Speakers (Boom-Box Aux) | playback |
| 1-5 | Speakers (Boom-Box Silent) | playback, always dropped |
| 1-6 | Line (Boom-Box Mic) | recording |
| 1-7 | Line (Boom-Box Stream) | recording |

They use pid.codes test product IDs 1209:0001 to 0007; a release needs
IDs of its own. Until the engine is connected, `--cable Game=Mic` joins a
playback device to a recording device (default: Game=Mic, Chat=Stream).
Game, Chat, Media and Aux were each tested into Mic or Stream: the tone
came back at full level and pitch with no dropouts and 35-42 ms of delay.

Windows makes new cards defaults by itself (it picked Chat and Silent for
Communications playback and Stream for both microphone roles). While
`boombox-vdev` runs, a guard puts back whatever default was there before
whenever Windows moves one onto a Boom-Box device.

### In Boom-Box (2026-12-13)

Settings → "Boom-Box devices" (`windows_virtual_devices`, off by default)
runs the same server inside Boom-Box, on 127.0.0.1:3241, and attaches the
seven cards with usbip-win2's `usbip.exe` (`crates/boombox-backend/src/windows/vdev.rs`):

- What programs play into Boom-Box Game, Chat, Media or Aux is added to
  that channel, through a `ClockBuffer` (the USB side runs on the system
  clock, the mixer on the headphones').
- A program whose live audio sessions are all on those four speakers is
  not also captured directly, so it is heard once, and it is not moved to
  the "Move apps to" device, so the device the user picked stays.
- Boom-Box Silent drops everything: a place to move apps to.
- Boom-Box Mic carries the cleaned microphone (silence while the mic
  output is forced off), Boom-Box Stream the stream mix (silence while
  Streamer Mode is off).
- With "make Boom-Box the default" on, Line (Boom-Box Mic) becomes the
  Windows default microphone for every role, in place of the cable's
  recording side. The existing default handling also undoes Windows
  picking the new cards as defaults on its own.
- usbip-win2 reconnects attached cards by itself, so after Boom-Box quits
  and starts again they come back. They are detached only when the
  setting is turned off (or found attached at start while it is off).

Tested live: all seven appeared, the default microphone moved to Boom-Box
Mic while playback defaults stayed, a tone into Boom-Box Game came out of
Boom-Box Stream (57 ms), a tone into Aux showed on the Aux meter, and the
test tool was not captured twice. Turning it off removed the devices and
put CABLE Output back as the microphone.

Still open:

- Not yet tried with real programs pointed at the devices (Discord on
  Boom-Box Chat and Boom-Box Mic, OBS on Boom-Box Stream).
- Turning the setting on and off from the window while running (tested
  only across restarts).
- Windows reports occasional capture "discontinuity" flags with no audio
  missing.
- usbip-win2 has to be installed; the installer would need to offer it.
  A release needs product IDs of its own instead of pid.codes test IDs.
### Surround on Boom-Box Game (2026-12-13)

Boom-Box Game is a 7.1 sound card (channel mask 0x063F: FL FR C LFE BL BR SL SR; 768-byte packets, under the full-speed limit of 1023). It has a new serial (BB0001S8) so Windows sets it up afresh. Windows may name it "Speakers (2- Boom-Box Game)" while the old stereo instance is remembered. The other six devices stay stereo.

Games that output 5.1 or 7.1 send every channel. Boom-Box turns them into headphone stereo as they arrive (`boombox-dsp/src/surround.rs`), before the engine, which stays stereo:

- **3D surround on** (Settings, Boom-Box devices, default on): each channel is placed around the head with a parametric head model (Brown and Duda, 1998). It uses the time difference between the ears plus a head-shadow filter per ear, and dulls sounds from behind (a high shelf, up to -7 dB above 3 kHz) so front and back differ. LFE goes to both ears unfiltered. There's no HRTF data set and nothing to license.
- **Off**: a plain fold-down (L = FL + 0.707 C + 0.5 LFE + 0.707 (BL + SL), and the same on the right).

Checked live with -40 dBFS tones, one channel at a time, recorded from Boom-Box Stream. Windows runs the device at 8 channels with mask 0x63f. The centre was equal in both ears. Side left was 5 dB louder on the left and 0.77 ms earlier. Front left was earlier on the left by 0.23 ms. Back right was louder on the right. Use `vdev-check --play Game --record Stream --channels 8 --channel N --peak-db -40` to repeat this.

## Proposed shape (own kernel driver)

Keep the driver as small as possible. It only moves audio between Windows
and shared ring buffers. All mixing, cleanup, EQ and routing stay in the
existing Rust engine in user mode.

```
 apps ──► "Boom-Box Game"   ┐
 apps ──► "Boom-Box Chat"   │  render endpoints  ──► ring buffers ──► engine
 apps ──► "Boom-Box Media"  │  (driver)                              (Rust,
 apps ──► "Boom-Box Aux"    ┘                                         as today)
                                                                        │
 Discord ◄── "Boom-Box Mic"     capture endpoints ◄── ring buffers ◄────┘
 OBS     ◄── "Boom-Box Stream"  (driver)
```

What this removes:

- **Process loopback and the park device.** Apps are moved straight onto
  "Boom-Box Game", "Boom-Box Chat" and so on, so they are never heard twice
  and nothing needs muting. This is how Sonar and Wave Link work.
- **VB-CABLE.** The cleaned voice goes to "Boom-Box Mic", which Boom-Box
  makes the default microphone, as it does with CABLE Output now.
- **The spare cable for streaming.** OBS captures "Boom-Box Stream".

## Signing is the real cost

- To develop it, Windows must be in test-signing mode (`bcdedit /set
  testsigning on`, then a reboot). Many anti-cheat systems (for example
  Vanguard, Easy Anti-Cheat and BattlEye) refuse to run in that mode, so
  driver work belongs on a separate test PC or a virtual machine, not the
  gaming PC.
- To ship it, the driver must be signed by Microsoft through attestation
  signing in the Partner Center hardware program. That needs an EV
  code-signing certificate, which is a yearly paid certificate tied to a
  verified identity, plus a Partner Center account.
- Every driver update goes through the same signing step.

## Plan

1. **No driver: an OBS source** (optional, can start now). Boom-Box shares
   the stream mix through shared memory, and a small OBS plugin adds it as a
   "Boom-Box Stream" source. This removes the spare cable for streaming
   without any driver. The mic still needs VB-CABLE.
2. **Driver prototype on a test machine.** Start from Microsoft's ACX sample,
   cut it down to the ring buffers, and add the endpoints above. Write it in
   C first, from the sample, or in Rust with generated ACX bindings (slower
   to get working, but matches the rest of the project). Test-signing only,
   never on the gaming PC.
3. **Engine backend.** A new Windows backend path that reads and writes the
   driver's ring buffers instead of process loopback and WASAPI cables. Keep
   the current path as the fallback when the driver is missing.
4. **Signing and installer.** Get the EV certificate, attestation-sign the
   package, and install it with `pnputil` from the setup zip. Uninstall
   removes it.

## Decisions for you

- Whether to do step 1 (the OBS source) first, since it needs no driver.
- Whether to buy an EV certificate and register in Partner Center. Without
  them the driver can never be installed on anyone else's PC.
- Where driver testing happens: a second PC or a virtual machine.
- Whether to write the driver in C first or go straight to Rust.

## Sources

- [Towards Rust in Windows drivers (Microsoft)](https://techcommunity.microsoft.com/blog/WindowsDriverDev/towards-rust-in-windows-drivers/4449718)
- [ACX audio class extensions overview](https://learn.microsoft.com/en-gb/WINDOWS-HARDWARE/DRIVERS/audio/acx-audio-class-extensions-overview)
- [SysVAD virtual audio device driver sample](https://learn.microsoft.com/en-us/samples/microsoft/windows-driver-samples/sysvad-virtual-audio-device-driver-sample)
- [SDCA virtual audio device driver sample (ACX)](https://learn.microsoft.com/en-us/samples/microsoft/windows-driver-samples/sdcavad/)
