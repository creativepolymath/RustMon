# RustMon

A tiny GKrellM-style system monitor for Windows, written in Rust with plain Win32 + GDI
(no web view, no GPU context). ~350 KB exe, ~10 MB private memory, near-zero CPU.

Shows: host + clock, CPU chart + per-core bars, GPU chart, NPU chart (when the PC has one), network traffic chart, memory, temperatures, fans, uptime.

## Build / run

```powershell
cargo build --release
.\target\release\rustmon.exe
```

The app icon is `assets/rustmon.ico`, embedded at build time by `build.rs`. To tweak it, edit
and re-run the generator: `powershell -NoProfile -File assets\make_icon.ps1`.

## Using it

- **Drag** anywhere to move; it snaps to screen edges. Position is remembered.
- **Right-click** for the menu: Sensors, Always on top, Transparent background, Opacity, Width, Layout,
  Lock position, Show in taskbar, Fahrenheit, Edit config, Exit.
- **Ctrl + mouse wheel** changes opacity.
- **Layout** switches between *Vertical* (one stacked column, GKrellM style) and *Horizontal*
  (a wide strip: CPU, GPU, NPU, NET, MEM + temperatures and fans side by side, with host,
  uptime, source and clock on one top line). In horizontal mode *Width* sets each column's width.
- *Transparent background* makes the panel background see-through (only charts and text remain);
  clicks on the see-through parts pass to the window underneath.
- **Temperatures** show one reading each for *CPU*, *GPU*, *RAM*, *SSD* and *Board*: the device's headline
  sensor where it has one (e.g. Tctl/Tdie), otherwise its hottest, and embedded-controller readings only
  as a fallback. Sensors → *Show every temperature sensor* lists all of them instead.
- **Sensor names** in the full list follow one scheme, device then part: *CPU*, *CPU CCD 1*, *GPU Hot Spot*, *RAM 2*,
  *SSD Sensor 1*, *Board System*; *(EC)* marks a laptop embedded-controller reading. Devices are numbered
  only when there are several (*SSD 1*, *SSD 2*). Rules live in `src/names.rs`.
- **Sensors menu** lists every temperature and fan sensor found, with live values. Tick or untick
  each one to show or hide it; *Rescan now* probes all sources again immediately (they are also
  re-probed automatically every 10 s, so starting LibreHardwareMonitor later just works).
  *Hide stopped fans while others spin* (on by default) hides 0 rpm readings, usually empty motherboard
  headers; when every fan is idle they stay listed.
- **Fans** each get an icon: grey and still when stopped, blue and spinning when running, faster at
  higher rpm. The animation only runs while a fan spins and redraws just the icons (about 3% of one
  core while animating, nothing when idle).

Settings live in `%APPDATA%\RustMon\rustmon.ini`. `sensor_include` / `sensor_exclude` take
comma-separated substrings to filter the temperature/fan lists, and `chart_height` sets the
height of the CPU/GPU/network charts (default 90). Restart after editing these.

## Where the numbers come from

| Data | Source | Notes |
|---|---|---|
| CPU total / per core | PDH performance counters | Matches Task Manager |
| CPU clock | PDH `Processor Frequency` × `% Processor Performance` | Task Manager's "Speed"; shown under the CPU % |
| GPU clock | HWiNFO → LibreHardwareMonitor ("GPU Core") → NVML | Shown under the GPU %; hidden when no source is available |
| GPU usage | PDH `GPU Engine` counters + DXCore | Any vendor (AMD / Intel / NVIDIA). Busiest hardware graphics adapter; NPUs and the software renderer are excluded |
| NPU usage | PDH `GPU Engine` counters + DXCore + Device Manager | Same number Task Manager shows. AMD (no DXCore entry: compute-only adapter), Intel / Qualcomm (DXCore ML-only adapter). Chart hidden on PCs without an NPU |
| Memory | `GlobalMemoryStatusEx` | |
| Temperatures | HWiNFO → LibreHardwareMonitor → ACPI thermal zones (+ NVML) | First available wins |
| Fans | HWiNFO → LibreHardwareMonitor → NVML (GPU fan %) | Motherboard, CPU and GPU fans |
| Network | `GetIfTable2` | Physical adapters only (no double-counting via Hyper-V/WSL/VPN adapters). Orange = download, pink = upload; scale adapts to the visible peak |

Windows has **no built-in API for fan speeds or real CPU/GPU die temperatures**; reading them needs
a kernel driver. Without extra software you get the ACPI thermal zones (board/chassis sensors).
For full temperatures and fans, run one of these in the background and RustMon picks it up
automatically (no restart needed):

- [LibreHardwareMonitor](https://github.com/LibreHardwareMonitor/LibreHardwareMonitor) (free, open source).
  Run it as administrator, then turn on **Options → Remote Web Server → Run**: LHM 0.9.6+ no longer has a
  WMI provider, and RustMon reads `data.json` from that web server (port from LHM's settings, default 8085).
  Older LHM versions are still read over WMI. Tip: Options → "Start minimized" + "Run on Windows startup".
  The Fans section says what is missing (LHM not running, web server off, or no fans reported).
- [HWiNFO](https://www.hwinfo.com/) with *Settings → Shared Memory Support* enabled.


Laptop fans are often controlled by the embedded controller and may not be visible even to these tools.
