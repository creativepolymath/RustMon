#![windows_subsystem = "windows"]
//! RustMon: a tiny GKrellM-style floating system monitor for Windows.
//! Plain Win32 + GDI, no GPU context, no web view: a few MB of RAM.

mod config;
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
const HISTORY: usize = 1200;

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
        }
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
    height: i32,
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

    fn width_px(&self) -> i32 {
        self.px(self.cfg.width)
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

    fn measure(&self) -> i32 {
        let s = &self.snap;
        let ch = self.cfg.chart_height;
        let mut y = PAD + HEADER_H + GAP;
        y += ch + if s.cores.is_empty() { 0 } else { 3 + CORE_H } + GAP; // CPU
        y += if s.gpu.is_some() { ch } else { ROW_H } + GAP; // GPU
        if s.npu.is_some() {
            y += ch + GAP; // NPU
        }
        y += ch + GAP; // network
        y += BAR_H + GAP; // memory
        y += TITLE_H + ROW_H * self.visible_temps().len().max(1) as i32 + GAP;
        let fans = self.visible_fans().len() as i32;
        if fans > 0 {
            y += TITLE_H + ROW_H * fans + GAP;
        } else if !s.fan_capable {
            y += TITLE_H + ROW_H + GAP; // hint row
        }
        y += FOOTER_H + PAD;
        self.px(y)
    }

    fn visible_temps(&self) -> Vec<&Reading> {
        self.snap.temps.iter().filter(|r| self.cfg.shows_sensor(&r.label)).collect()
    }

    fn visible_fans(&self) -> Vec<&Reading> {
        self.snap
            .fans
            .iter()
            .filter(|r| self.cfg.shows_sensor(&r.label) && !(self.cfg.hide_stopped_fans && r.value <= 0.0))
            .collect()
    }

    /// Take a fresh snapshot from the sensor thread. Returns the new height if it changed.
    fn pull(&mut self) -> Option<i32> {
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
        let h = self.measure();
        (h != self.height).then(|| {
            self.height = h;
            h
        })
    }

    fn fmt_temp(&self, c: f32) -> String {
        if self.cfg.fahrenheit {
            format!("{:.0}°F", c * 1.8 + 32.0)
        } else {
            format!("{:.0}°C", c)
        }
    }

    unsafe fn paint(&self, hdc: HDC, w: i32, h: i32) {
        let t = Theme::new(self.cfg.transparent_bg);
        let shadow = self.cfg.transparent_bg;
        let s = &self.snap;
        SetBkMode(hdc, TRANSPARENT);

        fill(hdc, RECT { left: 0, top: 0, right: w, bottom: h }, t.bg);
        if !self.cfg.transparent_bg {
            frame(hdc, RECT { left: 0, top: 0, right: w, bottom: h }, t.frame);
        }

        let (x0, x1) = (self.px(PAD), w - self.px(PAD));
        let row = |y: i32, hh: i32| RECT { left: x0 + self.px(2), top: y, right: x1 - self.px(2), bottom: y + hh };
        let mut y = self.px(PAD);

        // Header: host name + clock
        let hh = self.px(HEADER_H);
        SelectObject(hdc, self.font_bold.into());
        text(hdc, &self.host, row(y, hh), DT_LEFT, t.text, shadow);
        let st = GetLocalTime();
        SelectObject(hdc, self.font.into());
        text(hdc, &format!("{:02}:{:02}", st.wHour, st.wMinute), row(y, hh), DT_RIGHT, t.dim, shadow);
        y += hh + self.px(GAP);

        // CPU chart + per-core strip
        let ch = self.px(self.cfg.chart_height);
        let r = RECT { left: x0, top: y, right: x1, bottom: y + ch };
        self.chart_base(hdc, r, &t);
        self.series(hdc, r, &self.cpu_hist, 100.0, t.cpu, Some(t.cpu_fill));
        frame(hdc, r, t.frame);
        self.chart_labels(hdc, r, 0, "CPU", &format!("{:.0}%", s.cpu), t.text);
        y += ch;
        if !s.cores.is_empty() {
            y += self.px(3);
            let n = s.cores.len() as i32;
            let cw = x1 - x0;
            let bh = self.px(CORE_H);
            let fill_b = CreateSolidBrush(t.cpu);
            let bg_b = CreateSolidBrush(t.chart_bg);
            for (i, v) in s.cores.iter().enumerate() {
                let i = i as i32;
                let (l, r) = (x0 + i * cw / n, x0 + (i + 1) * cw / n - 1);
                let r = r.max(l + 1);
                FillRect(hdc, &RECT { left: l, top: y, right: r, bottom: y + bh }, bg_b);
                let fh = ((v / 100.0) * bh as f32).round() as i32;
                if fh > 0 {
                    FillRect(hdc, &RECT { left: l, top: y + bh - fh, right: r, bottom: y + bh }, fill_b);
                }
            }
            let _ = DeleteObject(fill_b.into());
            let _ = DeleteObject(bg_b.into());
            y += bh;
        }
        y += self.px(GAP);

        // GPU
        if let Some(g) = s.gpu {
            let r = RECT { left: x0, top: y, right: x1, bottom: y + ch };
            self.chart_base(hdc, r, &t);
            self.series(hdc, r, &self.gpu_hist, 100.0, t.gpu, Some(t.gpu_fill));
            frame(hdc, r, t.frame);
            self.chart_labels(hdc, r, 0, "GPU", &format!("{:.0}%", g), t.text);
            y += ch;
        } else {
            let rh = self.px(ROW_H);
            SelectObject(hdc, self.font_bold.into());
            text(hdc, "GPU", row(y, rh), DT_LEFT, t.text, shadow);
            SelectObject(hdc, self.font.into());
            text(hdc, "n/a", row(y, rh), DT_RIGHT, t.dim, shadow);
            y += rh;
        }
        y += self.px(GAP);

        // NPU (only on machines that have one)
        if let Some(n) = s.npu {
            let r = RECT { left: x0, top: y, right: x1, bottom: y + ch };
            self.chart_base(hdc, r, &t);
            self.series(hdc, r, &self.npu_hist, 100.0, t.npu, Some(t.npu_fill));
            frame(hdc, r, t.frame);
            self.chart_labels(hdc, r, 0, "NPU", &format!("{:.0}%", n), t.text);
            y += ch + self.px(GAP);
        }

        // Network: download filled, upload as a line, auto-scaled to the visible peak.
        let r = RECT { left: x0, top: y, right: x1, bottom: y + ch };
        let visible = (r.right - r.left - 2).max(0) as usize;
        let peak = self
            .rx_hist
            .iter()
            .rev()
            .take(visible)
            .chain(self.tx_hist.iter().rev().take(visible))
            .fold(0.0f32, |a, &b| a.max(b));
        let scale = nice_scale(peak);
        self.chart_base(hdc, r, &t);
        self.series(hdc, r, &self.rx_hist, scale, t.rx, Some(t.rx_fill));
        self.series(hdc, r, &self.tx_hist, scale, t.tx, None);
        frame(hdc, r, t.frame);
        self.chart_labels(hdc, r, 0, "NET", &format!("\u{2193} {}", fmt_rate(s.net_rx)), t.rx);
        self.chart_labels(hdc, r, 1, "", &format!("\u{2191} {}", fmt_rate(s.net_tx)), t.tx);
        SelectObject(hdc, self.font_small.into());
        let sr = RECT { left: r.left + self.px(4), top: r.bottom - self.px(16), right: r.right, bottom: r.bottom - self.px(1) };
        text(hdc, &format!("scale {}", fmt_rate(scale)), sr, DT_LEFT, t.dim, true);
        y += ch + self.px(GAP);

        // Memory bar
        let bh = self.px(BAR_H);
        let r = RECT { left: x0, top: y, right: x1, bottom: y + bh };
        fill(hdc, r, t.chart_bg);
        if s.mem_total > 0 {
            let fw = ((s.mem_used as f64 / s.mem_total as f64) * (x1 - x0) as f64) as i32;
            fill(hdc, RECT { right: x0 + fw, ..r }, t.mem_fill);
        }
        frame(hdc, r, t.frame);
        let gb = |b: u64| b as f64 / (1u64 << 30) as f64;
        self.chart_labels(hdc, r, 0, "MEM", &format!("{:.1} / {:.1} G", gb(s.mem_used), gb(s.mem_total)), t.text);
        y += bh + self.px(GAP);

        // Temperatures
        let temps = self.visible_temps();
        y = self.list(hdc, y, "Temperatures", &temps, "none", &t, |r| (self.fmt_temp(r.value), temp_color(r.value)));
        y += self.px(GAP);

        // Fans: only when a fan-capable source is present, with a hint otherwise.
        let fans = self.visible_fans();
        if !fans.is_empty() || !s.fan_capable {
            let hint = "needs LibreHardwareMonitor";
            y = self.list(hdc, y, "Fans", &fans, hint, &t, |r| {
                let v = if r.unit == "%" { format!("{:.0}%", r.value) } else { format!("{:.0} rpm", r.value) };
                (v, t.text)
            });
            y += self.px(GAP);
        }

        // Footer: uptime + data source
        let fh = self.px(FOOTER_H);
        let secs = GetTickCount64() / 1000;
        let (d, hr, m) = (secs / 86400, secs / 3600 % 24, secs / 60 % 60);
        let up = if d > 0 { format!("up {d}d {hr}h {m:02}m") } else { format!("up {hr}h {m:02}m") };
        SelectObject(hdc, self.font_small.into());
        text(hdc, &up, row(y, fh), DT_LEFT, t.dim, shadow);
        text(hdc, s.source, row(y, fh), DT_RIGHT, t.dim, shadow);
    }

    unsafe fn list(
        &self,
        hdc: HDC,
        mut y: i32,
        title: &str,
        items: &[&Reading],
        empty_msg: &str,
        t: &Theme,
        val: impl Fn(&Reading) -> (String, COLORREF),
    ) -> i32 {
        let shadow = self.cfg.transparent_bg;
        let (x0, x1) = (self.px(PAD + 2), self.width_px() - self.px(PAD + 2));
        let th = self.px(TITLE_H);
        let rh = self.px(ROW_H);
        SelectObject(hdc, self.font_bold.into());
        text(hdc, title, RECT { left: x0, top: y, right: x1, bottom: y + th }, DT_LEFT, t.text, shadow);
        fill(hdc, RECT { left: x0, top: y + th - self.px(2), right: x1, bottom: y + th - self.px(2) + 1 }, t.frame);
        y += th;
        if items.is_empty() {
            SelectObject(hdc, self.font_small.into());
            text(hdc, empty_msg, RECT { left: x0, top: y, right: x1, bottom: y + rh }, DT_LEFT | DT_END_ELLIPSIS, t.dim, shadow);
            return y + rh;
        }
        for &it in items {
            let (v, c) = val(it);
            let r = RECT { left: x0, top: y, right: x1, bottom: y + rh };
            SelectObject(hdc, self.font_bold.into());
            text(hdc, &v, r, DT_RIGHT, c, shadow);
            SelectObject(hdc, self.font.into());
            let lr = RECT { right: x1 - self.px(64), ..r };
            text(hdc, &it.label, lr, DT_LEFT | DT_END_ELLIPSIS, t.dim, shadow);
            y += rh;
        }
        y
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
    if let Some((w, h)) = with_app(|a| (a.width_px(), a.measure())) {
        with_app(|a| a.height = h);
        let _ = SetWindowPos(hwnd, None, 0, 0, w, h, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE);
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
}

unsafe fn show_menu(hwnd: HWND) {
    let Some((cfg, temps, fans, source)) =
        with_app(|a| (a.cfg.clone(), a.snap.temps.clone(), a.snap.fans.clone(), a.snap.source))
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
        let _ = AppendMenuW(sub, chk(cfg.hide_stopped_fans), ID_STOPPED_FANS, w!("Hide stopped fans"));
        let _ = AppendMenuW(sub, MF_SEPARATOR, 0, None);
        header(format!("Temperatures ({})", temps.len()));
        for (i, r) in temps.iter().enumerate() {
            let label = wide(&format!("{}\t{:.0}°C", r.label, r.value));
            let _ = AppendMenuW(sub, chk(cfg.shows_sensor(&r.label)), ID_TEMP_SENSOR + i, PCWSTR(label.as_ptr()));
        }
        let _ = AppendMenuW(sub, MF_SEPARATOR, 0, None);
        header(format!("Fans ({})", fans.len()));
        if fans.is_empty() {
            header("none - needs LibreHardwareMonitor or HWiNFO".into());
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

extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_SENSORS => {
                if let Some(Some(_)) = with_app(|a| a.pull()) {
                    resize(hwnd);
                }
                let _ = InvalidateRect(Some(hwnd), None, false);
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
                    a.height = a.measure();
                    (a.width_px(), a.height)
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
                height: 0,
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
            a.height = a.measure();
            (a.width_px(), a.height)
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
