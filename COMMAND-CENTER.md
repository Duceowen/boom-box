# Boom-Box Command Center

First working version of the gaming dashboard.

## Launch

Standalone:

```text
boombox-command-center.exe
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

1. Open HWiNFO64.
2. Open Options.
3. Enable **Shared Memory Support**.
4. Leave HWiNFO running in Sensors-only mode.

If HWiNFO shared memory is off, the dashboard still shows CPU/GPU/RAM/disk/network, and the Hardware panel shows `HWINFO // NOT RUNNING`.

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
