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

Still open:

- Windows reports some capture "discontinuity" flags (30-40 in 3.6 s)
  with no audio missing; probably those same resets.
- When the card first appeared, Windows made it the Communications
  playback device by itself. Boom-Box would need to correct that.
- Only one stereo output and one input so far. Next: Game, Chat, Media
  and Aux outputs, a silent "park" output, and Mic and Stream inputs, then
  connect it to the engine in place of process loopback.
- usbip-win2 has to be installed and the card attached at login.

To try it: `boombox-vdev` (add `BOOMBOX_VDEV_TRACE=1` for a request log),
then `usbip attach -r 127.0.0.1 -b 1-1`, then `vdev-check`, then
`usbip detach --all`.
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
