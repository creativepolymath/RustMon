#![windows_subsystem = "windows"]
//! RustMon: a tiny GKrellM-style floating system monitor for Windows.
//! Plain Win32 + GDI, no GPU context, no web view: a few MB of RAM.

mod config;
mod lhm;
mod fanicon;
mod names;
mod sensors;

use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use config::Config;
use sensors::{Reading, Snapshot, WM_SENSORS};
use windows::core::{w, Result, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::SystemInformation::{GetLocalTime, GetTickCount64};
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CONTROL};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::*;

// Menu command ids
const ID_TOPMOST: usize = 1;
const ID_TRANSPARENT_BG: usize = 2;
const ID_TASKBAR: usize = 3;
const ID_LOCK: usize = 4;
const ID_FAHRENHEIT: usize = 5;
const ID_OPEN_CFG: usize = 6;
const ID_EXIT: usize = 7;
const ID_RESCAN: usize = 8;
const ID_STOPPED_FANS: usize = 9;
const ID_LAYOUT_VERTICAL: usize = 10;
const ID_LAYOUT_HORIZONTAL: usize = 11;
const ID_ALL_TEMPS: usize = 12;
const ID_TEMP_SENSOR: usize = 5000; // + index into snapshot temps
const ID_FAN_SENSOR: usize = 7000; // + index into snapshot fans
const ID_OPACITY: usize = 100; // + percent
const ID_WIDTH: usize = 1000; // + width

// Layout, in 96-DPI pixels
// (chart height comes from the config: `chart_height`)
const PAD: i32 = 5;
const GAP: i32 = 6;
const HEADER_H: i32 = 20;
const CORE_H: i32 = 22;
const BAR_H: i32 = 20;
const TITLE_H: i32 = 20;
const ROW_H: i32 = 20;
const FOOTER_H: i32 = 18;
const FAN_ICON: i32 = 16;
/// Fan animation timer id and frame interval (~30 fps; only runs while a fan spins).
const ANIM_TIMER: usize = 1;
const ANIM_MS: u32 = 33;
const HISTORY: usize = 1200;

/// The panels the window is built from; `layout()` decides where each one goes.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Sec {
    Header,
    Footer,
    /// Horizontal layout only: header + footer folded into one top strip
    Status,
    Cpu,
    Gpu,
    Npu,
    Net,
    Mem,
    Temps,
    Fans,
}

const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF(r as u32 | (g as u32) << 8 | (b as u32) << 16)
}
/// Colour keyed out when "transparent background" is on (near-black so text fringes look like a shadow).
const KEY: COLORREF = rgb(1, 1, 1);

struct Theme {
    bg: COLORREF,
    chart_bg: COLORREF,
    frame: COLORREF,
    grid: COLORREF,
    text: COLORREF,
    dim: COLORREF,
    cpu: COLORREF,
    cpu_fill: COLORREF,
    gpu: COLORREF,
    gpu_fill: COLORREF,
    npu: COLORREF,
    npu_fill: COLORREF,
    mem_fill: COLORREF,
    rx: COLORREF,
    rx_fill: COLORREF,
    tx: COLORREF,
    fan: COLORREF,
}

impl Theme {
    fn new(transparent: bool) -> Self {
        Self {
            bg: if transparent { KEY } else { rgb(22, 25, 29) },
            chart_bg: if transparent { KEY } else { rgb(10, 12, 15) },
            frame: rgb(58, 64, 72),
            grid: rgb(34, 38, 44),
            text: rgb(222, 226, 230),
            dim: rgb(140, 148, 158),
            cpu: rgb(90, 225, 130),
            cpu_fill: rgb(28, 105, 58),
            gpu: rgb(95, 180, 255),
            gpu_fill: rgb(32, 80, 135),
            npu: rgb(185, 140, 255),
            npu_fill: rgb(72, 50, 125),
            mem_fill: rgb(150, 110, 35),
            rx: rgb(255, 150, 70),
            rx_fill: rgb(115, 62, 28),
            tx: rgb(235, 110, 235),
            fan: rgb(110, 195, 255),
        }
    }
}

/// Short text for the Fans section when no fan is shown, or None to hide the section.
fn fan_hint(s: &Snapshot) -> Option<&'static str> {
    use lhm::LhmState::*;
    match s.lhm {
        WebServerOff => Some("turn on LHM web server"),
        Unreachable => Some("LHM web server unreachable"),
        Ok => Some("LHM reports no fans"),
        NotRunning if !s.fan_capable => Some("needs LibreHardwareMonitor"),
        NotRunning => None,
    }
}

/// Longer explanation for the Sensors menu.
fn fan_hint_long(state: lhm::LhmState) -> &'static str {
    use lhm::LhmState::*;
    match state {
        WebServerOff => "LHM is running: enable Options > Remote Web Server > Run",
        Unreachable => "LHM web server is on but not answering (authentication on?)",
        Ok => "LibreHardwareMonitor reports no fan sensors on this PC",
        NotRunning => "start LibreHardwareMonitor (as administrator) or HWiNFO",
    }
}

fn temp_color(c: f32) -> COLORREF {
    if c < 60.0 {
        rgb(120, 220, 140)
    } else if c < 80.0 {
        rgb(240, 190, 70)
    } else {
        rgb(255, 95, 85)
    }
}

struct App {
    cfg: Config,
    shared: Arc<Mutex<Option<Snapshot>>>,
    rescan: Arc<AtomicBool>,
    snap: Snapshot,
    cpu_hist: VecDeque<f32>,
    gpu_hist: VecDeque<f32>,
    npu_hist: VecDeque<f32>,
    rx_hist: VecDeque<f32>,
    tx_hist: VecDeque<f32>,
    host: String,
    dpi: u32,
    font: HFONT,
    font_bold: HFONT,
    font_small: HFONT,
    win_size: (i32, i32),
    /// Rotor angle per fan label, advanced by the animation timer
    fan_angles: std::collections::HashMap<String, f32>,
    last_frame: std::time::Instant,
    anim_on: bool,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

/// Run `f` against the app state. Never hold this across calls that pump messages
/// (TrackPopupMenu, SetWindowPos, ...) because the window proc re-enters.
fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|a| a.try_borrow_mut().ok().and_then(|mut g| g.as_mut().map(f)))
}

impl App {
    fn px(&self, v: i32) -> i32 {
        (v * self.dpi as i32 + 48) / 96
    }

    fn make_fonts(&mut self) {
        unsafe {
            for f in [self.font, self.font_bold, self.font_small] {
                if !f.is_invalid() {
                    let _ = DeleteObject(f.into());
                }
            }
            // ClearType fringes look bad against a colour key; use greyscale AA there.
            let q = if self.cfg.transparent_bg { ANTIALIASED_QUALITY } else { CLEARTYPE_QUALITY };
            let mk = |h: i32, weight: i32| {
                CreateFontW(
                    -h,
                    0,
                    0,
                    0,
                    weight,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET,
                    OUT_DEFAULT_PRECIS,
                    CLIP_DEFAULT_PRECIS,
                    q,
                    (DEFAULT_PITCH.0 | FF_SWISS.0) as u32,
                    w!("Segoe UI"),
                )
            };
            self.font = mk(self.px(13), FW_NORMAL.0 as i32);
            self.font_bold = mk(self.px(13), FW_SEMIBOLD.0 as i32);
            self.font_small = mk(self.px(11), FW_NORMAL.0 as i32);
        }
    }

    /// Height of one section in 96-DPI pixels.
    fn sec_h(&self, sec: Sec) -> i32 {
        let s = &self.snap;
        let ch = self.cfg.chart_height;
        match sec {
            Sec::Header | Sec::Status => HEADER_H,
            Sec::Footer => FOOTER_H,
            Sec::Cpu => ch + if s.cores.is_empty() { 0 } else { 3 + CORE_H },
            Sec::Gpu => {
                if s.gpu.is_some() {
                    ch
                } else {
                    ROW_H
                }
            }
            Sec::Npu | Sec::Net => ch,
            Sec::Mem => BAR_H,
            Sec::Temps => TITLE_H + ROW_H * self.visible_temps().len().max(1) as i32,
            Sec::Fans => TITLE_H + ROW_H * self.visible_fans().len().max(1) as i32,
        }
    }

    /// Fans get a section when there is something to show, or a hint when no source can read them.
    fn has_fans(&self) -> bool {
        !self.visible_fans().is_empty() || self.fan_empty_msg().is_some()
    }

    /// What the Fans section says when it has no rows, or None to leave the section out.
    fn fan_empty_msg(&self) -> Option<&'static str> {
        let s = &self.snap;
        if !self.visible_fans().is_empty() {
            return None;
        }
        if !s.fans.is_empty() {
            return None; // fans exist but the user unticked them all
        }
        fan_hint(s)
    }

    /// Where every section goes, in device pixels, plus the window size.
    /// Vertical: one column (GKrellM style). Horizontal: a status strip on top and one
    /// column per monitor beside each other; each column is `width` wide.
    fn layout(&self) -> (i32, i32, Vec<(Sec, RECT)>) {
        let (pad, gap) = (self.px(PAD), self.px(GAP));
        let colw = self.px(self.cfg.width) - 2 * pad;
        let mut out = Vec::new();

        let mut columns: Vec<Vec<Sec>> = vec![vec![Sec::Cpu], vec![Sec::Gpu]];
        if self.snap.npu.is_some() {
            columns.push(vec![Sec::Npu]);
        }
        columns.push(vec![Sec::Net]);
        columns.push(vec![Sec::Mem, Sec::Temps]);
        if self.has_fans() {
            columns.push(vec![Sec::Fans]);
        }

        // Stack sections top-down from y; returns the y just below the last one.
        let stack = |secs: &[Sec], x: i32, mut y: i32, out: &mut Vec<(Sec, RECT)>| {
            for (i, &sec) in secs.iter().enumerate() {
                if i > 0 {
                    y += gap;
                }
                let h = self.px(self.sec_h(sec));
                out.push((sec, RECT { left: x, top: y, right: x + colw, bottom: y + h }));
                y += h;
            }
            y
        };

        if self.cfg.horizontal {
            let n = columns.len() as i32;
            let w = 2 * pad + n * colw + (n - 1) * gap;
            let sh = self.px(HEADER_H);
            out.push((Sec::Status, RECT { left: pad, top: pad, right: w - pad, bottom: pad + sh }));
            let top = pad + sh + gap;
            let mut bottom = top;
            for (i, col) in columns.iter().enumerate() {
                let x = pad + i as i32 * (colw + gap);
                bottom = bottom.max(stack(col, x, top, &mut out));
            }
            // Stretch single-chart columns to the strip height so all bottoms line up.
            let has_gpu_chart = self.snap.gpu.is_some();
            for (sec, r) in out.iter_mut() {
                let chart = matches!(sec, Sec::Cpu | Sec::Npu | Sec::Net) || (*sec == Sec::Gpu && has_gpu_chart);
                if chart {
                    r.bottom = bottom;
                }
            }
            (w, bottom + pad, out)
        } else {
            let mut secs = vec![Sec::Header];
            secs.extend(columns.into_iter().flatten());
            secs.push(Sec::Footer);
            let bottom = stack(&secs, pad, pad, &mut out);
            (2 * pad + colw, bottom + pad, out)
        }
    }

    fn size(&self) -> (i32, i32) {
        let (w, h, _) = self.layout();
        (w, h)
    }

    fn visible_temps(&self) -> Vec<&Reading> {
        // Default: one reading each for CPU, GPU, RAM, SSD, Board; optionally every sensor.
        let list = if self.cfg.all_temps { &self.snap.temps } else { &self.snap.temp_summary };
        list.iter().filter(|r| self.cfg.shows_sensor(&r.label)).collect()
    }

    /// Fans to list. "Hide stopped fans" drops 0 rpm fans only while others are spinning
    /// (empty motherboard headers); when every fan is idle they stay, drawn as still icons.
    fn visible_fans(&self) -> Vec<&Reading> {
        let shown: Vec<&Reading> = self.snap.fans.iter().filter(|r| self.cfg.shows_sensor(&r.label)).collect();
        if self.cfg.hide_stopped_fans && shown.iter().any(|r| r.value > 0.0) {
            shown.into_iter().filter(|r| r.value > 0.0).collect()
        } else {
            shown
        }
    }

    /// Where each listed fan's icon sits (device pixels), with its label and spin rate.
    fn fan_icons(&self) -> Vec<(RECT, String, f32)> {
        let Some((_, r)) = self.layout().2.into_iter().find(|(s, _)| *s == Sec::Fans) else {
            return Vec::new();
        };
        let (rh, isz) = (self.px(ROW_H), self.px(FAN_ICON));
        let left = r.left + self.px(2);
        let top = r.top + self.px(TITLE_H);
        self.visible_fans()
            .iter()
            .enumerate()
            .map(|(i, f)| {
                let y = top + i as i32 * rh + (rh - isz) / 2;
                let rect = RECT { left, top: y, right: left + isz, bottom: y + isz };
                (rect, f.label.clone(), fanicon::spin_rate(f.value, f.unit))
            })
            .collect()
    }

    fn any_fan_spinning(&self) -> bool {
        self.visible_fans().iter().any(|f| f.value > 0.0)
    }

    /// Draw one fan icon into `r` (background included, so it can be redrawn on its own).
    unsafe fn draw_fan_icon(&self, hdc: HDC, r: RECT, label: &str, spinning: bool, t: &Theme) {
        fill(hdc, r, t.bg);
        let angle = self.fan_angles.get(label).copied().unwrap_or(0.0);
        let color = if spinning { t.fan } else { t.dim };
        let (w, h) = ((r.right - r.left) as f32, (r.bottom - r.top) as f32);
        fanicon::draw(hdc, r.left as f32 + w / 2.0, r.top as f32 + h / 2.0, w.min(h) / 2.0, angle, color, t.chart_bg);
    }

    /// Animation frame: advance spinning fans and repaint only their icons, straight to the
    /// window (a full repaint at ~30 fps would cost far more than these few small squares).
    unsafe fn animate_fans(&mut self, hwnd: HWND) {
        let now = std::time::Instant::now();
        let dt = now.duration_since(self.last_frame).as_secs_f32().min(0.1);
        self.last_frame = now;
        let icons = self.fan_icons();
        for (_, label, rps) in &icons {
            let a = self.fan_angles.entry(label.clone()).or_insert(0.0);
            *a = (*a + std::f32::consts::TAU * rps * dt) % std::f32::consts::TAU;
        }
        let t = Theme::new(self.cfg.transparent_bg);
        let hdc = GetDC(Some(hwnd));
        for (r, label, rps) in icons.iter().filter(|i| i.2 > 0.0) {
            let (w, h) = (r.right - r.left, r.bottom - r.top);
            // Draw off-screen first so the icon never flickers.
            let mem = CreateCompatibleDC(Some(hdc));
            let bmp = CreateCompatibleBitmap(hdc, w, h);
            let old = SelectObject(mem, bmp.into());
            self.draw_fan_icon(mem, RECT { left: 0, top: 0, right: w, bottom: h }, label, *rps > 0.0, &t);
            let _ = BitBlt(hdc, r.left, r.top, w, h, Some(mem), 0, 0, SRCCOPY);
            SelectObject(mem, old);
            let _ = DeleteObject(bmp.into());
            let _ = DeleteDC(mem);
        }
        ReleaseDC(Some(hwnd), hdc);
    }

    /// Take a fresh snapshot from the sensor thread. Returns the new window size if it changed.
    fn pull(&mut self) -> Option<(i32, i32)> {
        let s = self.shared.lock().unwrap().take()?;
        for (hist, v) in [
            (&mut self.cpu_hist, s.cpu),
            (&mut self.gpu_hist, s.gpu.unwrap_or(0.0)),
            (&mut self.npu_hist, s.npu.unwrap_or(0.0)),
            (&mut self.rx_hist, s.net_rx),
            (&mut self.tx_hist, s.net_tx),
        ] {
            hist.push_back(v);
            while hist.len() > HISTORY {
                hist.pop_front();
            }
        }
        self.snap = s;
        let size = self.size();
        (size != self.win_size).then(|| {
            self.win_size = size;
            size
        })
    }

    fn fmt_temp(&self, c: f32) -> String {
        if self.cfg.fahrenheit {
            format!("{:.0}°F", c * 1.8 + 32.0)
        } else {
            format!("{:.0}°C", c)
        }
    }

    fn uptime(&self) -> String {
        let secs = unsafe { GetTickCount64() } / 1000;
        let (d, hr, m) = (secs / 86400, secs / 3600 % 24, secs / 60 % 60);
        if d > 0 {
            format!("up {d}d {hr}h {m:02}m")
        } else {
            format!("up {hr}h {m:02}m")
        }
    }

    unsafe fn paint(&self, hdc: HDC, w: i32, h: i32) {
        let t = Theme::new(self.cfg.transparent_bg);
        SetBkMode(hdc, TRANSPARENT);
        fill(hdc, RECT { left: 0, top: 0, right: w, bottom: h }, t.bg);
        if !self.cfg.transparent_bg {
            frame(hdc, RECT { left: 0, top: 0, right: w, bottom: h }, t.frame);
        }
        for (sec, r) in self.layout().2 {
            self.draw(hdc, sec, r, &t);
        }
    }

    unsafe fn draw(&self, hdc: HDC, sec: Sec, r: RECT, t: &Theme) {
        let shadow = self.cfg.transparent_bg;
        let s = &self.snap;
        // Text rows are inset slightly from the section edges.
        let inset = RECT { left: r.left + self.px(2), right: r.right - self.px(2), ..r };
        let clock = || {
            let st = GetLocalTime();
            format!("{:02}:{:02}", st.wHour, st.wMinute)
        };
        match sec {
            Sec::Header => {
                SelectObject(hdc, self.font_bold.into());
                text(hdc, &self.host, inset, DT_LEFT, t.text, shadow);
                SelectObject(hdc, self.font.into());
                text(hdc, &clock(), inset, DT_RIGHT, t.dim, shadow);
            }
            Sec::Footer => {
                SelectObject(hdc, self.font_small.into());
                text(hdc, &self.uptime(), inset, DT_LEFT, t.dim, shadow);
                text(hdc, s.source, inset, DT_RIGHT, t.dim, shadow);
            }
            Sec::Status => {
                // Horizontal mode: header and footer folded into one strip.
                SelectObject(hdc, self.font_bold.into());
                text(hdc, &self.host, inset, DT_LEFT, t.text, shadow);
                SelectObject(hdc, self.font.into());
                text(hdc, &clock(), inset, DT_RIGHT, t.dim, shadow);
                SelectObject(hdc, self.font_small.into());
                let mid = format!("{}   \u{00b7}   {}", self.uptime(), s.source);
                text(hdc, &mid, inset, DT_CENTER, t.dim, shadow);
            }
            Sec::Cpu => {
                // Chart fills the section above the per-core strip (taller when stretched).
                let strip = if s.cores.is_empty() { 0 } else { self.px(3 + CORE_H) };
                let c = RECT { bottom: r.bottom - strip, ..r };
                self.chart_base(hdc, c, t);
                self.series(hdc, c, &self.cpu_hist, 100.0, t.cpu, Some(t.cpu_fill));
                frame(hdc, c, t.frame);
                self.chart_labels(hdc, c, 0, "CPU", &format!("{:.0}%", s.cpu), t.text);
                if let Some(mhz) = s.cpu_mhz {
                    self.chart_labels(hdc, c, 1, "", &fmt_clock(mhz), t.cpu);
                }
                if !s.cores.is_empty() {
                    let y = c.bottom + self.px(3);
                    let n = s.cores.len() as i32;
                    let cw = r.right - r.left;
                    let bh = self.px(CORE_H);
                    let fill_b = CreateSolidBrush(t.cpu);
                    let bg_b = CreateSolidBrush(t.chart_bg);
                    for (i, v) in s.cores.iter().enumerate() {
                        let i = i as i32;
                        let (l, rr) = (r.left + i * cw / n, r.left + (i + 1) * cw / n - 1);
                        let rr = rr.max(l + 1);
                        FillRect(hdc, &RECT { left: l, top: y, right: rr, bottom: y + bh }, bg_b);
                        let fh = ((v / 100.0) * bh as f32).round() as i32;
                        if fh > 0 {
                            FillRect(hdc, &RECT { left: l, top: y + bh - fh, right: rr, bottom: y + bh }, fill_b);
                        }
                    }
                    let _ = DeleteObject(fill_b.into());
                    let _ = DeleteObject(bg_b.into());
                }
            }
            Sec::Gpu => match s.gpu {
                Some(g) => {
                    self.chart_base(hdc, r, t);
                    self.series(hdc, r, &self.gpu_hist, 100.0, t.gpu, Some(t.gpu_fill));
                    frame(hdc, r, t.frame);
                    self.chart_labels(hdc, r, 0, "GPU", &format!("{:.0}%", g), t.text);
                    if let Some(mhz) = s.gpu_mhz {
                        self.chart_labels(hdc, r, 1, "", &fmt_clock(mhz), t.gpu);
                    }
                }
                None => {
                    SelectObject(hdc, self.font_bold.into());
                    text(hdc, "GPU", inset, DT_LEFT, t.text, shadow);
                    SelectObject(hdc, self.font.into());
                    text(hdc, "n/a", inset, DT_RIGHT, t.dim, shadow);
                }
            },
            Sec::Npu => {
                self.chart_base(hdc, r, t);
                self.series(hdc, r, &self.npu_hist, 100.0, t.npu, Some(t.npu_fill));
                frame(hdc, r, t.frame);
                self.chart_labels(hdc, r, 0, "NPU", &format!("{:.0}%", s.npu.unwrap_or(0.0)), t.text);
            }
            Sec::Net => {
                // Download filled, upload as a line, auto-scaled to the visible peak.
                let visible = (r.right - r.left - 2).max(0) as usize;
                let peak = self
                    .rx_hist
                    .iter()
                    .rev()
                    .take(visible)
                    .chain(self.tx_hist.iter().rev().take(visible))
                    .fold(0.0f32, |a, &b| a.max(b));
                let scale = nice_scale(peak);
                self.chart_base(hdc, r, t);
                self.series(hdc, r, &self.rx_hist, scale, t.rx, Some(t.rx_fill));
                self.series(hdc, r, &self.tx_hist, scale, t.tx, None);
                frame(hdc, r, t.frame);
                self.chart_labels(hdc, r, 0, "NET", &format!("\u{2193} {}", fmt_rate(s.net_rx)), t.rx);
                self.chart_labels(hdc, r, 1, "", &format!("\u{2191} {}", fmt_rate(s.net_tx)), t.tx);
                SelectObject(hdc, self.font_small.into());
                let sr = RECT { left: r.left + self.px(4), top: r.bottom - self.px(16), right: r.right, bottom: r.bottom - self.px(1) };
                text(hdc, &format!("scale {}", fmt_rate(scale)), sr, DT_LEFT, t.dim, true);
            }
            Sec::Mem => {
                fill(hdc, r, t.chart_bg);
                if s.mem_total > 0 {
                    let fw = ((s.mem_used as f64 / s.mem_total as f64) * (r.right - r.left) as f64) as i32;
                    fill(hdc, RECT { right: r.left + fw, ..r }, t.mem_fill);
                }
                frame(hdc, r, t.frame);
                let gb = |b: u64| b as f64 / (1u64 << 30) as f64;
                self.chart_labels(hdc, r, 0, "MEM", &format!("{:.1} / {:.1} G", gb(s.mem_used), gb(s.mem_total)), t.text);
            }
            Sec::Temps => {
                let temps = self.visible_temps();
                self.list(hdc, inset, "Temperatures", &temps, "none", 0, t, |r| (self.fmt_temp(r.value), temp_color(r.value)));
            }
            Sec::Fans => {
                let fans = self.visible_fans();
                let hint = self.fan_empty_msg().unwrap_or("none");
                // Each row starts with a fan icon; the text is indented past it.
                let indent = self.px(FAN_ICON + 6);
                self.list(hdc, inset, "Fans", &fans, hint, indent, t, |r| {
                    if r.value <= 0.0 {
                        ("stopped".to_string(), t.dim)
                    } else if r.unit == "%" {
                        (format!("{:.0}%", r.value), t.text)
                    } else {
                        (format!("{:.0} rpm", r.value), t.text)
                    }
                });
                for (ir, label, rps) in self.fan_icons() {
                    self.draw_fan_icon(hdc, ir, &label, rps > 0.0, t);
                }
            }
        }
    }

    unsafe fn list(
        &self,
        hdc: HDC,
        area: RECT,
        title: &str,
        items: &[&Reading],
        empty_msg: &str,
        // Rows only (not the title) start this far in, to leave room for an icon.
        indent: i32,
        t: &Theme,
        val: impl Fn(&Reading) -> (String, COLORREF),
    ) {
        let shadow = self.cfg.transparent_bg;
        let (x0, x1) = (area.left, area.right);
        let mut y = area.top;
        let th = self.px(TITLE_H);
        let rh = self.px(ROW_H);
        SelectObject(hdc, self.font_bold.into());
        text(hdc, title, RECT { left: x0, top: y, right: x1, bottom: y + th }, DT_LEFT, t.text, shadow);
        fill(hdc, RECT { left: x0, top: y + th - self.px(2), right: x1, bottom: y + th - self.px(2) + 1 }, t.frame);
        y += th;
        if items.is_empty() {
            SelectObject(hdc, self.font_small.into());
            text(hdc, empty_msg, RECT { left: x0, top: y, right: x1, bottom: y + rh }, DT_LEFT | DT_END_ELLIPSIS, t.dim, shadow);
            return;
        }
        for &it in items {
            let (v, c) = val(it);
            let r = RECT { left: x0 + indent, top: y, right: x1, bottom: y + rh };
            SelectObject(hdc, self.font_bold.into());
            text(hdc, &v, r, DT_RIGHT, c, shadow);
            SelectObject(hdc, self.font.into());
            let lr = RECT { right: x1 - self.px(64), ..r };
            text(hdc, &it.label, lr, DT_LEFT | DT_END_ELLIPSIS, t.dim, shadow);
            y += rh;
        }
    }

    /// Chart background with quarter grid lines.
    unsafe fn chart_base(&self, hdc: HDC, r: RECT, t: &Theme) {
        fill(hdc, r, t.chart_bg);
        let hgt = r.bottom - r.top;
        for q in 1..4 {
            let gy = r.top + hgt * q / 4;
            fill(hdc, RECT { left: r.left + 1, top: gy, right: r.right - 1, bottom: gy + 1 }, t.grid);
        }
    }

    /// One scrolling series, newest sample at the right edge, 1 px per sample.
    unsafe fn series(&self, hdc: HDC, r: RECT, hist: &VecDeque<f32>, max: f32, line: COLORREF, fill_c: Option<COLORREF>) {
        let inner = (r.right - r.left - 2).max(0) as usize;
        let n = hist.len().min(inner);
        let fb = fill_c.map(|c| CreateSolidBrush(c));
        let lb = CreateSolidBrush(line);
        let lw = self.px(1).max(1);
        let bottom = r.bottom - 1;
        let usable = (r.bottom - r.top - 2) as f32;
        let mut prev_top: Option<i32> = None;
        for i in 0..n {
            let v = (hist[hist.len() - n + i] / max).clamp(0.0, 1.0);
            let x = r.right - 1 - n as i32 + i as i32;
            let top = bottom - (v * usable).round() as i32;
            if let Some(fb) = fb {
                if top < bottom {
                    FillRect(hdc, &RECT { left: x, top, right: x + 1, bottom }, fb);
                }
            }
            // Line: connect to previous sample so steep changes stay continuous.
            let (a, b) = match prev_top {
                Some(p) => (p.min(top), p.max(top)),
                None => (top, top),
            };
            FillRect(hdc, &RECT { left: x, top: a.min(bottom - lw), right: x + 1, bottom: (b + lw).min(bottom) }, lb);
            prev_top = Some(top);
        }
        if let Some(fb) = fb {
            let _ = DeleteObject(fb.into());
        }
        let _ = DeleteObject(lb.into());
    }

    /// Overlay text on a chart; `line` 0 is the top row, 1 the row below it.
    unsafe fn chart_labels(&self, hdc: HDC, r: RECT, line: i32, left: &str, right: &str, color: COLORREF) {
        let lh = self.px(18);
        let top = r.top + self.px(1) + line * lh;
        let tr = RECT { left: r.left + self.px(4), top, right: r.right - self.px(4), bottom: (top + lh).min(r.bottom) };
        SelectObject(hdc, self.font_bold.into());
        text(hdc, left, tr, DT_LEFT, rgb(222, 226, 230), true);
        text(hdc, right, tr, DT_RIGHT, color, true);
    }
}

/// "3.52 GHz" / "621 MHz"
fn fmt_clock(mhz: f32) -> String {
    if mhz >= 1000.0 {
        format!("{:.2} GHz", mhz / 1000.0)
    } else {
        format!("{:.0} MHz", mhz)
    }
}

/// Bytes/second as a short human string.
fn fmt_rate(b: f32) -> String {
    const K: f32 = 1024.0;
    let (v, unit) = if b < K {
        return format!("{:.0} B/s", b);
    } else if b < K * K {
        (b / K, "KB/s")
    } else if b < K * K * K {
        (b / (K * K), "MB/s")
    } else {
        (b / (K * K * K), "GB/s")
    };
    if v < 10.0 {
        format!("{v:.1} {unit}")
    } else {
        format!("{v:.0} {unit}")
    }
}

/// Smallest 1/2/5 step (in B, KB, MB, GB per second) that fits `peak`, never below
/// 16 KB/s so an idle link stays flat instead of magnifying background chatter.
fn nice_scale(peak: f32) -> f32 {
    let want = peak.max(16.0 * 1024.0);
    let mut base = 1.0f32;
    loop {
        for m in [1.0, 2.0, 5.0, 10.0, 20.0, 50.0, 100.0, 200.0, 500.0] {
            if base * m >= want {
                return base * m;
            }
        }
        base *= 1024.0;
    }
}

unsafe fn fill(hdc: HDC, r: RECT, c: COLORREF) {
    let b = CreateSolidBrush(c);
    FillRect(hdc, &r, b);
    let _ = DeleteObject(b.into());
}

unsafe fn frame(hdc: HDC, r: RECT, c: COLORREF) {
    let b = CreateSolidBrush(c);
    FrameRect(hdc, &r, b);
    let _ = DeleteObject(b.into());
}

unsafe fn text(hdc: HDC, s: &str, r: RECT, fmt: DRAW_TEXT_FORMAT, c: COLORREF, shadow: bool) {
    // An empty slice hands DrawTextW a dangling pointer, which crashes USER32.
    if s.is_empty() {
        return;
    }
    let mut buf: Vec<u16> = s.encode_utf16().collect();
    let fmt = fmt | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX;
    if shadow {
        SetTextColor(hdc, COLORREF(0));
        let mut r2 = RECT { left: r.left + 1, top: r.top + 1, right: r.right + 1, bottom: r.bottom + 1 };
        DrawTextW(hdc, &mut buf, &mut r2, fmt);
    }
    SetTextColor(hdc, c);
    let mut r = r;
    DrawTextW(hdc, &mut buf, &mut r, fmt);
}

fn ex_style(cfg: &Config) -> WINDOW_EX_STYLE {
    let mut ex = WS_EX_LAYERED;
    if cfg.topmost {
        ex |= WS_EX_TOPMOST;
    }
    ex |= if cfg.show_in_taskbar { WS_EX_APPWINDOW } else { WS_EX_TOOLWINDOW };
    ex
}

unsafe fn apply_layered(hwnd: HWND, cfg: &Config) {
    let alpha = (cfg.opacity.clamp(10, 100) * 255 / 100) as u8;
    let mut flags = LWA_ALPHA;
    if cfg.transparent_bg {
        flags |= LWA_COLORKEY;
    }
    let _ = SetLayeredWindowAttributes(hwnd, KEY, alpha, flags);
}

unsafe fn work_area_for(r: &RECT) -> RECT {
    let mon = MonitorFromRect(r, MONITOR_DEFAULTTONEAREST);
    let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
    let _ = GetMonitorInfoW(mon, &mut mi);
    mi.rcWork
}

/// Snap to monitor work-area edges while dragging, like GKrellM.
unsafe fn snap(r: &mut RECT) {
    let wa = work_area_for(r);
    let d = 12;
    let (w, h) = (r.right - r.left, r.bottom - r.top);
    if (r.left - wa.left).abs() < d {
        r.left = wa.left;
    } else if (wa.right - r.right).abs() < d {
        r.left = wa.right - w;
    }
    if (r.top - wa.top).abs() < d {
        r.top = wa.top;
    } else if (wa.bottom - r.bottom).abs() < d {
        r.top = wa.bottom - h;
    }
    r.right = r.left + w;
    r.bottom = r.top + h;
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

unsafe fn resize(hwnd: HWND) {
    if let Some((w, h)) = with_app(|a| {
        a.win_size = a.size();
        a.win_size
    }) {
        // Keep the whole window on its monitor (switching to horizontal makes it much wider).
        let mut r = RECT::default();
        let _ = GetWindowRect(hwnd, &mut r);
        let wa = work_area_for(&r);
        let x = r.left.min(wa.right - w).max(wa.left);
        let y = r.top.min(wa.bottom - h).max(wa.top);
        let _ = SetWindowPos(hwnd, None, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
        let _ = InvalidateRect(Some(hwnd), None, false);
        if (x, y) != (r.left, r.top) {
            with_app(|a| {
                a.cfg.x = x;
                a.cfg.y = y;
            });
        }
    }
}

unsafe fn show_menu(hwnd: HWND) {
    let Some((cfg, temps, fans, source, lhm_state)) = with_app(|a| {
        let temps = if a.cfg.all_temps { a.snap.temps.clone() } else { a.snap.temp_summary.clone() };
        (a.cfg.clone(), temps, a.snap.fans.clone(), a.snap.source, a.snap.lhm)
    })
    else {
        return;
    };
    let Ok(m) = CreatePopupMenu() else { return };
    let chk = |b: bool| if b { MF_STRING | MF_CHECKED } else { MF_STRING };

    // Sensors: every temperature/fan found by the last scan, tick to show.
    if let Ok(sub) = CreatePopupMenu() {
        let header = |text: String| {
            let w = wide(&text);
            let _ = AppendMenuW(sub, MF_STRING | MF_GRAYED, 0, PCWSTR(w.as_ptr()));
        };
        let src = if source.is_empty() { "scanning..." } else { source };
        header(format!("Source: {src}"));
        let _ = AppendMenuW(sub, MF_STRING, ID_RESCAN, w!("Rescan now"));
        let _ = AppendMenuW(sub, chk(cfg.hide_stopped_fans), ID_STOPPED_FANS, w!("Hide stopped fans while others spin"));
        let _ = AppendMenuW(sub, chk(cfg.all_temps), ID_ALL_TEMPS, w!("Show every temperature sensor"));
        let _ = AppendMenuW(sub, MF_SEPARATOR, 0, None);
        header(format!("Temperatures ({})", temps.len()));
        for (i, r) in temps.iter().enumerate() {
            let label = wide(&format!("{}\t{:.0}°C", r.label, r.value));
            let _ = AppendMenuW(sub, chk(cfg.shows_sensor(&r.label)), ID_TEMP_SENSOR + i, PCWSTR(label.as_ptr()));
        }
        let _ = AppendMenuW(sub, MF_SEPARATOR, 0, None);
        header(format!("Fans ({})", fans.len()));
        if fans.is_empty() {
            header(format!("none - {}", fan_hint_long(lhm_state)));
        }
        for (i, r) in fans.iter().enumerate() {
            let label = wide(&format!("{}\t{:.0} {}", r.label, r.value, r.unit));
            let _ = AppendMenuW(sub, chk(cfg.shows_sensor(&r.label)), ID_FAN_SENSOR + i, PCWSTR(label.as_ptr()));
        }
        let _ = AppendMenuW(m, MF_POPUP, sub.0 as usize, w!("Sensors"));
        let _ = AppendMenuW(m, MF_SEPARATOR, 0, None);
    }
    let _ = AppendMenuW(m, chk(cfg.topmost), ID_TOPMOST, w!("Always on top"));
    let _ = AppendMenuW(m, chk(cfg.transparent_bg), ID_TRANSPARENT_BG, w!("Transparent background"));
    if let Ok(sub) = CreatePopupMenu() {
        for p in (10..=100).rev().step_by(10) {
            let label = wide(&format!("{p}%"));
            let _ = AppendMenuW(sub, chk(cfg.opacity == p), ID_OPACITY + p as usize, PCWSTR(label.as_ptr()));
        }
        let _ = AppendMenuW(m, MF_POPUP, sub.0 as usize, w!("Opacity\tCtrl+Wheel"));
    }
    if let Ok(sub) = CreatePopupMenu() {
        for (wd, name) in [(150, "Narrow"), (180, "Normal"), (220, "Wide"), (260, "Extra wide")] {
            let label = wide(name);
            let _ = AppendMenuW(sub, chk(cfg.width == wd), ID_WIDTH + wd as usize, PCWSTR(label.as_ptr()));
        }
        let _ = AppendMenuW(m, MF_POPUP, sub.0 as usize, w!("Width"));
    }
    if let Ok(sub) = CreatePopupMenu() {
        let radio = |on: bool| if on { MF_STRING | MF_CHECKED } else { MF_STRING };
        let _ = AppendMenuW(sub, radio(!cfg.horizontal), ID_LAYOUT_VERTICAL, w!("Vertical"));
        let _ = AppendMenuW(sub, radio(cfg.horizontal), ID_LAYOUT_HORIZONTAL, w!("Horizontal"));
        let _ = AppendMenuW(m, MF_POPUP, sub.0 as usize, w!("Layout"));
    }
    let _ = AppendMenuW(m, MF_SEPARATOR, 0, None);
    let _ = AppendMenuW(m, chk(cfg.locked), ID_LOCK, w!("Lock position"));
    let _ = AppendMenuW(m, chk(cfg.show_in_taskbar), ID_TASKBAR, w!("Show in taskbar"));
    let _ = AppendMenuW(m, chk(cfg.fahrenheit), ID_FAHRENHEIT, w!("Fahrenheit"));
    let _ = AppendMenuW(m, MF_SEPARATOR, 0, None);
    let _ = AppendMenuW(m, MF_STRING, ID_OPEN_CFG, w!("Edit config file..."));
    let _ = AppendMenuW(m, MF_STRING, ID_EXIT, w!("Exit"));

    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let _ = SetForegroundWindow(hwnd);
    let cmd = TrackPopupMenu(m, TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY, pt.x, pt.y, None, hwnd, None).0 as usize;
    let _ = DestroyMenu(m);
    if cmd == 0 {
        return;
    }

    match cmd {
        ID_TOPMOST => {
            let top = with_app(|a| {
                a.cfg.topmost = !a.cfg.topmost;
                a.cfg.topmost
            })
            .unwrap_or(true);
            let after = if top { HWND_TOPMOST } else { HWND_NOTOPMOST };
            let _ = SetWindowPos(hwnd, Some(after), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        }
        ID_TRANSPARENT_BG => {
            with_app(|a| {
                a.cfg.transparent_bg = !a.cfg.transparent_bg;
                a.make_fonts();
            });
        }
        ID_TASKBAR => {
            let ex = with_app(|a| {
                a.cfg.show_in_taskbar = !a.cfg.show_in_taskbar;
                ex_style(&a.cfg)
            })
            .unwrap_or_default();
            let _ = ShowWindow(hwnd, SW_HIDE);
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex.0 as isize);
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
        ID_LOCK => {
            with_app(|a| a.cfg.locked = !a.cfg.locked);
        }
        ID_FAHRENHEIT => {
            with_app(|a| a.cfg.fahrenheit = !a.cfg.fahrenheit);
        }
        ID_OPEN_CFG => {
            with_app(|a| a.cfg.save());
            let p = wide(&config::path().to_string_lossy());
            ShellExecuteW(Some(hwnd), w!("open"), PCWSTR(p.as_ptr()), None, None, SW_SHOWNORMAL);
        }
        ID_EXIT => {
            let _ = DestroyWindow(hwnd);
            return;
        }
        ID_RESCAN => {
            with_app(|a| a.rescan.store(true, Ordering::Relaxed));
        }
        ID_LAYOUT_VERTICAL | ID_LAYOUT_HORIZONTAL => {
            with_app(|a| a.cfg.horizontal = cmd == ID_LAYOUT_HORIZONTAL);
            resize(hwnd);
        }
        ID_ALL_TEMPS => {
            with_app(|a| a.cfg.all_temps = !a.cfg.all_temps);
            resize(hwnd);
        }
        ID_STOPPED_FANS => {
            with_app(|a| a.cfg.hide_stopped_fans = !a.cfg.hide_stopped_fans);
            resize(hwnd);
        }
        c if (ID_TEMP_SENSOR..ID_TEMP_SENSOR + temps.len()).contains(&c)
            || (ID_FAN_SENSOR..ID_FAN_SENSOR + fans.len()).contains(&c) =>
        {
            let label = if c >= ID_FAN_SENSOR {
                fans[c - ID_FAN_SENSOR].label.clone()
            } else {
                temps[c - ID_TEMP_SENSOR].label.clone()
            };
            with_app(|a| {
                let h = &mut a.cfg.hidden_sensors;
                if let Some(pos) = h.iter().position(|x| *x == label) {
                    h.remove(pos);
                } else {
                    h.push(label);
                }
            });
            resize(hwnd);
        }
        c if (ID_WIDTH..ID_WIDTH + 1000).contains(&c) => {
            with_app(|a| a.cfg.width = (c - ID_WIDTH) as i32);
            resize(hwnd);
        }
        c if (ID_OPACITY..ID_OPACITY + 101).contains(&c) => {
            with_app(|a| a.cfg.opacity = (c - ID_OPACITY) as u32);
        }
        _ => {}
    }
    if let Some(cfg) = with_app(|a| {
        a.cfg.save();
        a.cfg.clone()
    }) {
        apply_layered(hwnd, &cfg);
    }
    let _ = InvalidateRect(Some(hwnd), None, false);
}

/// Run the fan animation timer only while a listed fan is spinning, so an idle monitor
/// costs nothing between sensor updates.
unsafe fn update_fan_timer(hwnd: HWND) {
    let Some((want, on)) = with_app(|a| (a.any_fan_spinning(), a.anim_on)) else { return };
    if want && !on {
        SetTimer(Some(hwnd), ANIM_TIMER, ANIM_MS, None);
        with_app(|a| {
            a.anim_on = true;
            a.last_frame = std::time::Instant::now();
        });
    } else if !want && on {
        let _ = KillTimer(Some(hwnd), ANIM_TIMER);
        with_app(|a| a.anim_on = false);
    }
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_SENSORS => {
                if let Some(Some(_)) = with_app(|a| a.pull()) {
                    resize(hwnd);
                }
                update_fan_timer(hwnd);
                let _ = InvalidateRect(Some(hwnd), None, false);
                LRESULT(0)
            }
            WM_TIMER if wp.0 == ANIM_TIMER => {
                with_app(|a| a.animate_fans(hwnd));
                LRESULT(0)
            }
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut ps);
                let mut rc = RECT::default();
                let _ = GetClientRect(hwnd, &mut rc);
                let (w, h) = (rc.right, rc.bottom);
                // Double-buffer to avoid flicker.
                let mem = CreateCompatibleDC(Some(hdc));
                let bmp = CreateCompatibleBitmap(hdc, w, h);
                let old = SelectObject(mem, bmp.into());
                with_app(|a| a.paint(mem, w, h));
                let _ = BitBlt(hdc, 0, 0, w, h, Some(mem), 0, 0, SRCCOPY);
                SelectObject(mem, old);
                let _ = DeleteObject(bmp.into());
                let _ = DeleteDC(mem);
                let _ = EndPaint(hwnd, &ps);
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_NCHITTEST => {
                // Treat the whole window as a title bar so it can be dragged anywhere.
                let locked = with_app(|a| a.cfg.locked).unwrap_or(false);
                LRESULT(if locked { HTCLIENT } else { HTCAPTION } as isize)
            }
            WM_NCRBUTTONUP | WM_RBUTTONUP => {
                show_menu(hwnd);
                LRESULT(0)
            }
            WM_NCRBUTTONDOWN | WM_NCLBUTTONDBLCLK | WM_CONTEXTMENU => LRESULT(0),
            WM_MOVING => {
                snap(&mut *(lp.0 as *mut RECT));
                LRESULT(1)
            }
            WM_EXITSIZEMOVE => {
                let mut r = RECT::default();
                let _ = GetWindowRect(hwnd, &mut r);
                with_app(|a| {
                    a.cfg.x = r.left;
                    a.cfg.y = r.top;
                    a.cfg.save();
                });
                LRESULT(0)
            }
            WM_MOUSEWHEEL => {
                if GetKeyState(VK_CONTROL.0 as i32) < 0 {
                    let delta = ((wp.0 >> 16) & 0xffff) as u16 as i16;
                    let step = if delta > 0 { 5 } else { -5 };
                    if let Some(cfg) = with_app(|a| {
                        a.cfg.opacity = (a.cfg.opacity as i32 + step).clamp(10, 100) as u32;
                        a.cfg.clone()
                    }) {
                        apply_layered(hwnd, &cfg);
                    }
                }
                LRESULT(0)
            }
            WM_DPICHANGED => {
                let dpi = (wp.0 & 0xffff) as u32;
                let suggested = *(lp.0 as *const RECT);
                if let Some((w, h)) = with_app(|a| {
                    a.dpi = dpi;
                    a.make_fonts();
                    a.win_size = a.size();
                    a.win_size
                }) {
                    let _ = SetWindowPos(hwnd, None, suggested.left, suggested.top, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
                }
                LRESULT(0)
            }
            WM_DESTROY => {
                with_app(|a| a.cfg.save());
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

fn main() -> Result<()> {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        fanicon::startup();
        let cfg = Config::load();
        let hinst = GetModuleHandleW(None)?;
        let class = w!("RustMonWindow");
        // Icon resource id 1 is embedded by build.rs (assets/rustmon.rc).
        let icon_id = PCWSTR(1 as *const u16);
        let load_icon = |size: i32| {
            LoadImageW(Some(hinst.into()), icon_id, IMAGE_ICON, size, size, LR_DEFAULTCOLOR)
                .map(|h| HICON(h.0))
                .unwrap_or_default()
        };
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst.into(),
            lpszClassName: class,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            hIcon: load_icon(GetSystemMetrics(SM_CXICON)),
            hIconSm: load_icon(GetSystemMetrics(SM_CXSMICON)),
            ..Default::default()
        };
        RegisterClassExW(&wc);

        let shared = Arc::new(Mutex::new(None));
        let rescan = Arc::new(AtomicBool::new(false));
        APP.with(|a| {
            *a.borrow_mut() = Some(App {
                cfg: cfg.clone(),
                shared: shared.clone(),
                rescan: rescan.clone(),
                snap: Snapshot::default(),
                cpu_hist: VecDeque::with_capacity(HISTORY),
                gpu_hist: VecDeque::with_capacity(HISTORY),
                npu_hist: VecDeque::with_capacity(HISTORY),
                rx_hist: VecDeque::with_capacity(HISTORY),
                tx_hist: VecDeque::with_capacity(HISTORY),
                host: std::env::var("COMPUTERNAME").unwrap_or_else(|_| "RustMon".into()),
                dpi: 96,
                font: HFONT::default(),
                font_bold: HFONT::default(),
                font_small: HFONT::default(),
                win_size: (0, 0),
                fan_angles: Default::default(),
                last_frame: std::time::Instant::now(),
                anim_on: false,
            })
        });

        let hwnd = CreateWindowExW(
            ex_style(&cfg),
            class,
            w!("RustMon"),
            WS_POPUP,
            0,
            0,
            100,
            100,
            None,
            None,
            Some(hinst.into()),
            None,
        )?;

        let dpi = GetDpiForWindow(hwnd).max(96);
        let (w, h) = with_app(|a| {
            a.dpi = dpi;
            a.make_fonts();
            a.win_size = a.size();
            a.win_size
        })
        .unwrap();

        // Restore the saved position if it is still on a monitor, else top-right of the primary.
        let saved = RECT { left: cfg.x, top: cfg.y, right: cfg.x + w, bottom: cfg.y + h };
        let (x, y) = if cfg.x != i32::MIN
            && !MonitorFromRect(&saved, MONITOR_DEFAULTTONULL).is_invalid()
        {
            (cfg.x, cfg.y)
        } else {
            let wa = work_area_for(&RECT::default());
            (wa.right - w - 12, wa.top + 12)
        };
        let _ = SetWindowPos(hwnd, None, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
        apply_layered(hwnd, &cfg);
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);


        let hw = hwnd.0 as isize;
        let interval = cfg.interval_ms;
        std::thread::spawn(move || sensors::run(shared, hw, interval, rescan));

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}
