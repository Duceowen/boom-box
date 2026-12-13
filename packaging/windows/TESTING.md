# Testing Boom-Box on Windows 11

This zip is a portable build. Unzip it anywhere and run `boombox.exe`. It does not need Rust or an installer. Keep the included DLLs and `models` folder beside the executable; the speaker model and ONNX Runtime are optional at runtime and stay unloaded until used.

Windows may show a SmartScreen prompt because the file is not signed. Choose "More info", then "Run anyway".

No console window opens with the program. The log is still written. To watch it live, start `boombox.exe --console`.

## What to try

1. Start something that plays sound (a browser video is enough). It should show up in the program list within a second or two. The log line says `programs playing:`.
2. Pin that program to Chat or Media. The pin is remembered. New programs go to Game unless you turn that off.
3. Open the equalizer on a channel and drag a band. The change is on the mix Boom-Box plays to the headphones.
4. Move the balance slider. Toward Game, Chat gets quieter. Toward Chat, Game gets quieter. Media and Aux stay put.
5. Talk into the microphone and switch the mic mode (Microphone, My voice), the noise reduction box, and the strength slider. Microphone without noise reduction is the default. Other programs do not hear the cleaned mic unless you pick a cable under "Virtual microphone".
6. Pick the microphone type and click Apply preset. Headset, dynamic, condenser, USB, and lavalier choices provide different starting points for the gate, compressor, and target-voice threshold.
7. Move Pitch or Formant / character away from zero to hear a natural voice-shape adjustment. Both start at zero and the shifter is not created until they are moved. Reset voice shape returns both to zero.
8. Select My voice, click Enroll my voice, and speak normally for three seconds. The profile is stored in Boom-Box's settings. This mode adds about 0.8 seconds of delay, uses more CPU and memory, and reduces rather than perfectly removes overlapping voices. Switch modes to unload the speaker model.

You may hear the program twice: once raw, once through Boom-Box. The line under the title shows the capture level of each program and the level after each fader. If capture stays at 0% while you can still hear the program, the faders are not on the path you are hearing.

"Hide each app's own playback" is off. Turning it on can also silence the capture on some Windows builds; if the capture number drops to 0%, Boom-Box turns the switch back off.

**Set as Windows default** is the only time Boom-Box changes Windows' devices. Playback is pointed at the silent sink, so new programs land there. Calls use the Chat output. Close the window and the previous devices come back. Boom-Box does not change a call app's own device unless you turn off "Leave this app's settings alone".

**Sink device (silent)** is where games and players go so you do not hear them twice. Call apps stay on the device they already use. Boom-Box captures what they play and applies Chat volume and EQ on top. If you hear a call twice, set that app's output to the headset's voice device inside the app.

Press the push-to-talk key in Discord. The short activation sound should still be audible on the Chat output. The log line `new session from` appears when that app opens another audio session. Chat does not fade in, and Boom-Box does not mute a call app.

Under the channel cards, each call app asks who cleans its microphone. Leave it on "Let the app handle it" unless you want Boom-Box's chain. If you choose Boom-Box's chain, follow the steps in that app (input device, then turn its own suppression off). Copy puts those steps on the clipboard. Done, check again looks at which microphone the app has opened. Boom-Box never edits that app's settings for you. The Clean preset is a gentle compressor, with an 80 Hz high-pass and a safety limiter.

The first window is a short setup guide. Chat apps start on Chat, browsers and players on Media, games on Game. Wallpaper and launchers stay off a channel until you pin them. Drag a name onto a channel, or right-click it and choose Move to.

A headset with a Game output and a Voice output starts on Game. The faders and the equalizer change Boom-Box's mix, which is played to that output.

## Quit so mutes are restored

Close the window with the title-bar button, or Alt+F4. Boom-Box then unmutes every program it muted and clears every output move it made. Wait until the window is gone before you start it again.

Do not end the process from Task Manager if you can avoid it. A killed process cannot undo those changes. If that happens, open the Windows volume mixer (right-click the speaker icon, then Volume mixer) and unmute the program. If you had used "Move apps to", set that program's output back to Default in the same mixer.

The "start when I log in" checkbox writes a Run key named Boom-Box. Uncheck it to remove the key.

## Where things are written

| What | Path |
| --- | --- |
| Log | `%LOCALAPPDATA%\Boom-Box\logs\boombox.log` |
| Settings | `%APPDATA%\Boom-Box\config.json` |
| Single-instance lock | `%APPDATA%\Boom-Box\boombox.pid` |

The log is appended and flushed as it is written. A panic is written there too. If the window fails or audio does not move, send that file. To start completely fresh, quit Boom-Box and delete those two Boom-Box folders.

## What this build cannot do

It does not create new speakers or a new microphone. Those need a driver, and this zip does not contain one. Headphones are whatever output you pick (empty means the Windows default). A capture tool pointed at a game hears that game before Boom-Box's equalizer.
