# Boom-Box Command Center

First working version of the gaming dashboard.

## Launch

Standalone:

```text
boom-box-command-center.exe
```

Or:

```text
Start Command Center.cmd
```

The window opens automatically on the smallest detected monitor.

## Profiles

Buttons at the top:

- **Auto** — follows Elite Dangerous when it is running
- **Gaming** — GPU/CPU focused
- **Elite** — Elite Dangerous status
- **Webgame** — memory/browser focused
- **System** — hardware details

## What it shows

- CPU usage and name
- GPU usage and name
- RAM used/total
- Disk free/total
- Network throughput
- History graphs
- Elite Dangerous process/system/ship from the journal
- SSSS sidetone and AEC status from its log

## Temperature data

The dashboard reads HWiNFO shared memory when available.

To enable it:

1. Open HWiNFO64 and click **Settings**.
2. On the **General / User Interface** tab, enable **Shared Memory Support** and **Show Sensors on Startup**.
3. Click **OK**.
4. On the HWiNFO welcome screen, choose **Sensors-only** and click **Start**.

HWiNFO needs to stay running in the background. The free version turns Shared Memory Support off after 12 hours; restart HWiNFO to turn it back on (HWiNFO Pro does not have this limit).

If HWiNFO shared memory is off, the dashboard still shows CPU/GPU/RAM/disk/network, but all temperature, power, clock, and fan fields read `0`, and the Hardware panel shows `HWINFO // NOT RUNNING`.

## EDMC docking and session shutdown

Command Center docks beside EDMC (`EDMarketConnector.exe`) on the 4K work monitor — the largest non-primary display (currently 2560x1440 at 3440,0). The primary ultrawide is left for games and media, and the smallest 1080p display is left for Discord. EDMC goes in the left slot; Command Center sits immediately to its right, sharing the same top edge. If EDMC starts a few seconds after Command Center, the dashboard keeps looking for it for 20 seconds and docks it when it appears.

To make this part of the Elite session, add these two entries to the Side Launcher `userdata/config.json` `autostart` list, both with `close_on_exit: true`:

- `C:\Users\mrjon\Documents\Boom-Box Command Center\boom-box-command-center.exe`
- `C:\Program Files\HWiNFO64\HWiNFO64.exe`

Add the same two paths to `cleanup.close_on_exit` and to `wizard.answers.custom_apps`. The launcher then starts both with the game and closes them when Elite exits. Restarting HWiNFO each session resets the free-version 12-hour shared-memory limit.

## Notes

The first version collects data with Windows counters and WMI once per second. It does not install a driver or inject into games.

Future additions:

- HWiNFO sensor bridge
- FPS/frame time via PresentMon
- EDMC integration
- profile persistence
- click-through/always-on-top
- Start with Windows
- installer shortcut
