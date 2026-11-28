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
- **Sensors menu** lists every temperature and fan sensor found, with live values. Tick or untick
  each one to show or hide it; *Rescan now* probes all sources again immediately (they are also
  re-probed automatically every 10 s, so starting LibreHardwareMonitor later just works).
  *Hide stopped fans* (on by default) hides 0 rpm readings, which are usually empty headers.

Settings live in `%APPDATA%\RustMon\rustmon.ini`. `sensor_include` / `sensor_exclude` take
comma-separated substrings to filter the temperature/fan lists, and `chart_height` sets the
height of the CPU/GPU/network charts (default 90). Restart after editing these.

## Where the numbers come from

| Data | Source | Notes |
|---|---|---|
| CPU total / per core | PDH performance counters | Matches Task Manager |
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
  Run it as administrator; its WMI provider is on by default. Tip: Options → "Start minimized" + "Run on Windows startup".
- [HWiNFO](https://www.hwinfo.com/) with *Settings → Shared Memory Support* enabled.


Laptop fans are often controlled by the embedded controller and may not be visible even to these tools.
