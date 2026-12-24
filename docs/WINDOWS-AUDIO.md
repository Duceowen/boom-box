# Windows audio without a driver we ship

Boom-Box on Linux creates its own speakers. Windows will not let an ordinary program do that. This note is the path we actually take, what the code does, and what still needs an endpoint that already exists.

The Windows code has been cross-compiled for `x86_64-pc-windows-msvc` and it compiles in CI. It has not been run on a Windows machine from this repository. Where a behavior depends on a particular Windows build, the text says so.

## Recommended path

Ship the user-mode mixer. Do not ship a kernel driver, and do not redistribute someone else's signed driver.

1. Capture each program Boom-Box is managing with per-process loopback.
2. Run the same mixer as Linux (volume, equalizer, balance, microphone chain).
3. Play the headphone mix to the real headset the user picked.
4. If the user wants a single copy, or a microphone other programs can select, use a virtual cable they installed themselves. Boom-Box can point programs at that cable and can play the cleaned microphone into it. Boom-Box does not download the cable and does not include it in the zip.

That is worse than four real virtual speakers in two ways: latency is shared-mode latency, and a capture tool cannot select "Boom-Box Game" unless a cable exists. It is the path that ships without a signed driver, without asking the user to turn off Windows security, and without putting kernel code next to a game.

## What works in this tree

`crates/boombox-backend/src/windows` does the following. The decisions that do not need Windows are in `winplan` and have tests on every platform.

- List render and capture endpoints. The combo stores the MMDevice id. An empty output means the default render device.
- One capture thread per managed process: `AudioClient::new_application_loopback_client` (WASAPI process loopback, `AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK`), 48 kHz stereo float, shared mode, event driven, a 20 ms buffer, with the format converter on. The process tree is included.
- Mix those captures in the shared engine and write the headphone block to a shared-mode render client on the selected device. The block is 256 frames, the same as Linux.
- Optional, with the silence checkbox on: point that process at an existing render endpoint with `Windows.Media.Internal.AudioPolicyConfig`. The window calls this "Move apps to". The move is sent once per process and again only when the target changes. Every call restarts that program's stream, and repeating it every scan (0.75 s) cut a 20-40 ms hole each time. Clearing it, or quitting, puts each program back. A device that is the headphones, the microphone cable, or gone is never used.
- Optional, with the silence checkbox on and no "Move apps to" device: mute that process's own session with `ISimpleAudioVolume`, the same control as the system volume mixer. Boom-Box remembers what it muted and unmutes on exit, and after a crash on the next start.
- Optional: play the cleaned microphone into a playback device the user named. Other programs then record the capture side of that device, if the device has one.
- Capture the selected microphone (or the default one) and run it through the same voice chain. The meter shows the cleaned signal. Other programs hear it only if "Virtual microphone" points at a cable.
- The same settings file, and a "Start with Windows" entry under the `Run` key: `"<path>\boom-box.exe" --background`, which starts in the tray. Boom-Box rewrites the entry each time it starts while the option is on, so a moved install or an older entry is corrected.
- A log at `%LOCALAPPDATA%\Boom-Box\logs\boombox.log`, flushed as it is written, including panics. Settings stay in `%APPDATA%\Boom-Box\config.json`.

A program set to Direct is not captured. Unassigned programs go to Game when that routing option is on, matching Linux.

## Silent sink

Process loopback (`AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK`) is aimed at a process, not at an endpoint. The capture is the audio that process submits, whichever playback device it is pointed at. Moving that process onto a different render endpoint with the per-app policy therefore takes the untreated copy off the headset without taking it out of the capture. Boom-Box plays the processed mix to the headphones and puts the per-app route back on exit.

That is the default on Windows when no virtual cable is installed: Boom-Box picks an endpoint you are unlikely to be listening to (a monitor output, or a streaming endpoint) and offers it as **Sink device (silent)**. A normal speaker or DAC is not chosen for you, so it stays free for a channel such as Aux. A software endpoint that disappears when another program quits is not treated as a cable and is not used as this sink. A monitor that has speakers of its own will still play. A virtual input that plays nowhere on its own, such as Voicemeeter Input with the Voicemeeter window closed, is a good choice and is what the tested setup uses. The policy call is undocumented and can fail until the program has an audio session.

`boombox.exe` is a Windows GUI program. Starting it does not open a console, and Boom-Box does not launch child processes. The log stays in `%LOCALAPPDATA%\Boom-Box\logs\boombox.log`. `boombox.exe --console` allocates a console for debugging.

A call app's notification and push-to-talk sounds are often a second session, sometimes on a different device, and often only a few dozen milliseconds long. Boom-Box watches every process of a call app, not only the one with a session on the default output, and it does not mute those sessions. Chat does not fade in, so that short sound is not ramped away. A new session from a captured process is logged as `new session from …`.

A program put on a channel is captured the same way: for as long as it runs, not only while it plays. Windows drops a quiet program's session after a few minutes, and picking it up again takes longer than a short alert lasts. A quiet launcher is let go while a program it started belongs on another channel, because a capture takes in the whole process tree. With "Sort new apps" on, a program heard for the first time is put on a channel by itself: games on Game, everything else on Aux. Games are recognised by their folder or by the scan of installed games. The choices are kept in `auto-channels.txt` next to the settings, and moving a program in the window always wins. Only the very first sound of a new program can still be missed, if it is short. Script hosts such as `python.exe` are not remembered, because one name stands for many programs.

Call apps (Discord, Teams, TeamSpeak, Zoom, Slack, Mumble, and the others in that list) are captured but not moved. Their own output, microphone, and noise suppression stay as the app set them. The Chat section asks who cleans the microphone for each of those apps. The recommended answer leaves the app's processing on. Choosing Boom-Box's chain turns on the cleaned microphone and shows the steps for that app. Boom-Box does not write the app's settings and does not drive its window. The only check it can make is which capture device that process has opened, and it shows a green line when that device is the one the cleaned mic is playing into.

**Set as Windows default** is the only control that changes Windows' own playback or communications devices. Playback (console and multimedia) is pointed at the silent sink, not at the headphones. Communications devices change only because that button was used. Quitting puts the previous devices back.

## What still needs an endpoint

A normal program cannot create a render endpoint or a capture endpoint. These stay out of reach until a driver, installed by the user or (later, separately) signed by us, creates them:

- Four outputs other programs can select by name (Game, Chat, Media, Aux).
- A capture endpoint for the cleaned microphone. Playing into a cable's playback side is the workaround. There is no workaround when no cable is installed: the cleaned microphone stays inside Boom-Box.
- A post-equalizer device a capture tool can record per channel. See the OBS section.
- A guaranteed single copy of each program. Process loopback does not detach the program from the device it is already using. Mute is the user-mode attempt. Moving the program onto a silent device is the reliable one. Both are offered. On Windows 11 build 26300, muting the session also silences the loopback: every app read 0% in Boom-Box while muted. That is why a "Move apps to" device, when set, is used instead of mute.

Passing a null device id to the policy class does not reliably mute a program. It tends to fall back to the system default. That is why mute is a separate call.

## Per-app loopback and per-app routing

Process loopback has existed since Windows 10 2004. It records one process. It does not create a device, and it does not stop the process rendering to the default speakers. Hearing both is the default failure mode. The mute checkbox and the "Move apps to" combo are the two mitigations.

The per-app default endpoint is not a documented SDK interface. Windows keeps it on the WinRT class `Windows.Media.Internal.AudioPolicyConfig`. Two interface ids are in use; the code tries the Windows 10 21H2 / Windows 11 id first (`ab3d4648-e242-459f-b02f-541c70306324`) and then the older one (`2a59116d-6c4f-45e0-a74f-707e3fef9258`). `SetPersistedDefaultAudioEndpoint` is vtable slot 25: three `IUnknown` methods, three `IInspectable` methods, nineteen internal methods, then this one. The call is made for the render flow and for the console, multimedia, and communications roles. The endpoint id is wrapped as `\\?\SWD#MMDEVAPI#{mmdevice-id}#{e6327cad-dcec-4949-ae8a-991e976a79d2}`. An HRESULT of `0x88890008` is treated as "this process has no audio session yet" and is not fatal.

That layout is reimplemented from the public description of the interface (the same one EarTrumpet documents). This repository does not copy that project's source.

The class is undocumented. A Windows update can move the slot or the id. The failure comes back as an error string in the log. The headphone mix still plays, because capture does not depend on the policy class.

## Cables someone else already signed

A cable is useful exactly because it is an endpoint we did not have to sign. The window lists every render device. A name that looks like a cable gets a banner so the user knows which combos to set. Detection is a name check only. Nothing is downloaded.

**VB-CABLE (VB-Audio).** Closed freeware. The publisher's terms are a personal-use donation license, not a free-software license, and they do not allow us to bundle the driver in a GPL program. A user may install it themselves. Boom-Box will see the device and can use it. We do not ship the installer, the driver, or a download link that pulls it in at build time.

**Virtual Audio Driver (VirtualDrivers / MikeTheTech).** The source is MIT. MIT covers that source. It does not cover a binary somebody else signed, and building it ourselves still means a WHCP submission (see the last section). We do not vendor the source and we do not redistribute a third-party signed build.

**Scream.** A virtual speaker that sends audio out as network RTP. It is not a local cable, and the extra hop is the wrong shape for a mixer that is trying to stay close to the headset. Not a candidate.

**Steam Streaming Speakers, and the SteamVR virtual device.** They exist while Steam streaming or VR is running. They are not a general-purpose device a user can rely on for a normal session. Not a candidate. Boom-Box does not depend on Steam.

Any other cable the user installs (a hardware loopback, a tool they already trust) works the same way: pick it in "Move apps to" and, if it has a recording side, in "Virtual microphone".

## APO

An Audio Processing Object is a signed component that loads inside the Windows audio engine and can filter one existing endpoint. It does not create Game, Chat, Media, and Aux. It cannot hand OBS four buses. It is also a worse neighbor for anti-cheat than a user-mode loopback, because it runs in the audio engine. We do not ship one. Per-channel EQ stays in the user-mode mixer.

## OBS and other capture tools

OBS Application Audio Capture uses the same process-loopback API. Pointed at a game, it hears that game **before** Boom-Box's volume and equalizer, because the loopback is the game's render, not Boom-Box's mix.

Pointed at Boom-Box itself, it hears what Boom-Box is rendering. When Boom-Box is only playing the headphone mix, that is the post-equalizer mix. When Boom-Box is also playing the cleaned microphone into a cable, both renders belong to the same process and a process loopback may sum them. That interaction has not been measured here. Treat "capture Boom-Box" as the post-EQ mix only when the virtual-microphone output is off.

A clean per-channel feed after EQ, the thing Linux exposes as `boombox_game_feed` and the rest, still needs either a playback endpoint per channel or a future OBS plugin that reads Boom-Box's mix directly. A plugin is the user-mode way to get there without a driver. It is not in this tree. Until it exists, the practical choices are: OBS Application Audio Capture on the game (pre-EQ), OBS Application Audio Capture on Boom-Box (the mixed result, with the caveat above), or a cable the user installed and that Boom-Box renders into.

## Virtual microphone

This is the hardest piece, and user mode does not solve it alone. A microphone other programs can select is a capture endpoint. Creating one is a driver.

The workaround in the window is "Virtual microphone": Boom-Box opens a render stream to the device you pick and writes the cleaned microphone there. You then select that device's recording side in the other program. VB-CABLE and similar tools expose exactly that pair (a playback side and a recording side). With the combo left empty, the meter still moves and no other program can hear the cleaned mic.

## Latency, CPU, anti-cheat

**Latency.** The loopback client and the render client each ask for a 20 ms shared buffer, and the mixer runs in 256-frame blocks (about 5 ms at 48 kHz). A reasonable expectation for the game path is roughly 30–50 ms on top of whatever the headset's own driver adds, before the voice models. Those models add their own delay on the microphone only (about 20 ms for Microphone with noise reduction, about 40 ms for My voice). A kernel cable in exclusive mode can be shorter. We have not measured this on hardware. Shared mode is also what lets Windows resample if the headset is not 48 kHz.

**CPU.** One capture thread per managed process, plus the mixer thread, plus the voice model on the microphone. A game, a voice chat, and a browser is the shape this is aimed at. Dozens of loopback clients cost more than one driver graph. The converter is on, so a program that renders at another rate does not have to match.

**Anti-cheat.** Boom-Box does not inject, does not hook a game, and does not load a kernel driver. The session list and the mute are the same APIs as the volume mixer. Process loopback is the same API family as OBS. The per-app endpoint call is undocumented but it is a per-process setting, not code in the game. That is as friendly as this job gets, and it is not a promise: a game can still object to its output device being changed. A driver we shipped would be a worse conversation with anti-cheat, not a better one.

## Only if we later ship our own driver

This is not the plan. It is here so a later decision does not have to rediscover it.

A kernel driver on a normal PC has to be signed in a way Windows trusts. Test-signing is for a lab machine with Secure Boot off. It is not a release.

To submit a driver, the publisher needs an EV code-signing certificate from a certificate authority Microsoft lists, and a Hardware Dev Center account that has that certificate on it. Budget a few hundred US dollars a year for the certificate and get a current quote.

Microsoft then offers two signatures:

- **Attestation signing.** Microsoft signs without the Hardware Lab Kit tests. Their table still says that is trusted on Windows 10 desktop and later for a local install. It is not a certification, and it is not how you publish on Windows Update for everyone.
- **WHCP (Windows Hardware Compatibility Program).** You run the Hardware Lab Kit and submit the logs. This is what Windows Server requires, and it is what a general Windows Update release needs.

**The April 2026 Windows Driver Policy is the practical constraint.** Microsoft's support page says new kernel drivers should go through WHCP. The policy starts in an audit mode (the driver still loads, and Windows writes an event) and can later switch to enforcement. In enforcement, a kernel driver that is not WHCP-signed, and is not on a small legacy allow list, is blocked. An admin can turn the policy off. We should not ask people to do that.

Read that as: an attestation-only driver may load while a machine is still in audit mode, and may stop loading later. A driver we stood behind would be WHCP, not attestation alone. Confirm the current page before spending money. Pages used for this note:

- Driver signing requirements: `https://learn.microsoft.com/en-us/windows-hardware/drivers/dashboard/code-signing-reqs`
- Signing options: `https://learn.microsoft.com/en-us/windows-hardware/drivers/dashboard/driver-signing-offerings`
- Attestation: `https://learn.microsoft.com/en-us/windows-hardware/drivers/dashboard/code-signing-attestation`
- Windows Driver Policy (April 2026, with a July 2026 follow-up on how an admin disables it): the Microsoft Support article "The Windows Driver Policy"

The lab kit's audio tests were written for hardware. A software-only cable may not have a clean playlist. That is an unknown. Microsoft's SysVAD sample is the usual starting point. This repository does not copy it. The sample's license has to be read before any of that code is brought in, and a built copy still has to be signed.

`boombox-engine` already names the channels and does the mixing. A future driver would only have to create endpoints. The mixer and the settings file stay.
