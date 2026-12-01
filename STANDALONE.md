# Running Boom-Box without Pinokio

Boom-Box is a normal Windows program. Pinokio is only an optional launcher.

## GitHub installer

Download `Boom-Box-Setup-<version>.zip` from GitHub Releases, unzip it, and
run `Install Boom-Box.cmd`. The wizard chooses the install folder, optionally
creates a desktop shortcut, optionally enables Start with Windows, and can
launch the app when finished. No administrator rights are required.

The installer writes per-user Start Menu shortcuts and can be removed with the
Uninstall Boom-Box shortcut. Settings and logs are kept on uninstall.

## Portable folder

Copy these files into one folder:

```text
boom-box.exe
run-standalone.cmd
models\voxceleb_resnet34_LM.onnx
```

Run `run-standalone.cmd`. It clears Pinokio's XDG environment variables so settings,
logs, and recovery state go to the normal Windows locations:

```text
Settings:  %APPDATA%\Boom-Box\config.json
Log:       %LOCALAPPDATA%\Boom-Box\logs\boombox.log
Recovery:  %APPDATA%\Boom-Box\restore.txt
```

You can also run the executable directly by double-clicking it.

## Command line

```text
Boom-Box.exe                 normal window
Boom-Box.exe --console       window plus diagnostic console
Boom-Box.exe --headless      audio engine only; press Enter to stop
Boom-Box.exe --background    start hidden (used by login autostart)
Boom-Box.exe --help          show help
```

`--headless` is useful for running Boom-Box as a dedicated audio service without
a window. It still restores muted apps and output devices when stopped normally.

## Closing safely

Close the window normally, or use the tray icon's **Quit Boom-Box**. If the
process is killed, Boom-Box restores any muted app sessions on the next launch
from the recovery file.

Do not delete the `Boom-Box` folders while Boom-Box is running.
