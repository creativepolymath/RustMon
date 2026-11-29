//! Tiny key=value config stored at %APPDATA%\RustMon\rustmon.ini

use std::path::PathBuf;

#[derive(Clone, Debug)]
pub struct Config {
    /// Window position (i32::MIN = not set yet -> top-right of primary monitor)
    pub x: i32,
    pub y: i32,
    /// Window width in 96-DPI pixels
    pub width: i32,
    /// Height of each chart (CPU, GPU, network) in 96-DPI pixels
    pub chart_height: i32,
    /// Whole-window opacity, percent (10..=100)
    pub opacity: u32,
    pub topmost: bool,
    /// Make the window background fully see-through (only charts/text remain)
    pub transparent_bg: bool,
    pub show_in_taskbar: bool,
    pub locked: bool,
    pub fahrenheit: bool,
    pub interval_ms: u32,
    /// Comma-separated, case-insensitive substrings. If non-empty, only matching sensors are shown.
    pub sensor_include: Vec<String>,
    /// Comma-separated, case-insensitive substrings. Matching sensors are hidden.
    pub sensor_exclude: Vec<String>,
    /// Exact sensor labels hidden from the right-click Sensors menu ('|'-separated in the file).
    pub hidden_sensors: Vec<String>,
    /// Hide fans reading 0 rpm (usually empty motherboard headers).
    pub hide_stopped_fans: bool,
    /// Panels side by side in a strip instead of stacked in a column.
    pub horizontal: bool,
    /// List every temperature sensor instead of one each for CPU, GPU, RAM, SSD, Board.
    pub all_temps: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            x: i32::MIN,
            y: i32::MIN,
            width: 180,
            chart_height: 90,
            opacity: 90,
            topmost: true,
            transparent_bg: false,
            show_in_taskbar: false,
            locked: false,
            fahrenheit: false,
            interval_ms: 1000,
            sensor_include: Vec::new(),
            sensor_exclude: Vec::new(),
            hidden_sensors: Vec::new(),
            hide_stopped_fans: true,
            horizontal: false,
            all_temps: false,
        }
    }
}

pub fn path() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("RustMon").join("rustmon.ini")
}

fn parse_bool(v: &str) -> Option<bool> {
    match v.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn parse_list(v: &str) -> Vec<String> {
    v.split(',')
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect()
}

impl Config {
    pub fn load() -> Self {
        let mut c = Config::default();
        let Ok(text) = std::fs::read_to_string(path()) else {
            return c;
        };
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else { continue };
            let (k, v) = (k.trim().to_ascii_lowercase(), v.trim());
            match k.as_str() {
                "x" => c.x = v.parse().unwrap_or(c.x),
                "y" => c.y = v.parse().unwrap_or(c.y),
                "width" => c.width = v.parse::<i32>().unwrap_or(c.width).clamp(120, 400),
                "chart_height" => c.chart_height = v.parse::<i32>().unwrap_or(c.chart_height).clamp(24, 300),
                "opacity" => c.opacity = v.parse::<u32>().unwrap_or(c.opacity).clamp(10, 100),
                "topmost" => c.topmost = parse_bool(v).unwrap_or(c.topmost),
                "transparent_bg" => c.transparent_bg = parse_bool(v).unwrap_or(c.transparent_bg),
                "show_in_taskbar" => c.show_in_taskbar = parse_bool(v).unwrap_or(c.show_in_taskbar),
                "locked" => c.locked = parse_bool(v).unwrap_or(c.locked),
                "fahrenheit" => c.fahrenheit = parse_bool(v).unwrap_or(c.fahrenheit),
                "interval_ms" => {
                    c.interval_ms = v.parse::<u32>().unwrap_or(c.interval_ms).clamp(250, 10_000)
                }
                "sensor_include" => c.sensor_include = parse_list(v),
                "sensor_exclude" => c.sensor_exclude = parse_list(v),
                "hidden_sensors" => {
                    c.hidden_sensors =
                        v.split('|').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
                }
                "hide_stopped_fans" => c.hide_stopped_fans = parse_bool(v).unwrap_or(c.hide_stopped_fans),
                "layout" => c.horizontal = v.eq_ignore_ascii_case("horizontal"),
                "all_temps" => c.all_temps = parse_bool(v).unwrap_or(c.all_temps),
                _ => {}
            }
        }
        c
    }

    pub fn save(&self) {
        let p = path();
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let pos = |v: i32| if v == i32::MIN { String::new() } else { v.to_string() };
        let text = format!(
            "# RustMon settings. Most of these can be changed from the right-click menu.\n\
             # sensor_include / sensor_exclude take comma-separated, case-insensitive\n\
             # substrings matched against temperature/fan labels. hidden_sensors holds exact\n\
             # labels ('|'-separated) and is easiest to manage from right-click > Sensors.\n\
             # Restart RustMon after editing this file by hand.\n\
             x = {}\ny = {}\nwidth = {}\nchart_height = {}\nopacity = {}\ntopmost = {}\ntransparent_bg = {}\n\
             show_in_taskbar = {}\nlocked = {}\nfahrenheit = {}\ninterval_ms = {}\n\
             sensor_include = {}\nsensor_exclude = {}\nhidden_sensors = {}\nhide_stopped_fans = {}\nlayout = {}\nall_temps = {}\n",
            pos(self.x),
            pos(self.y),
            self.width,
            self.chart_height,
            self.opacity,
            self.topmost,
            self.transparent_bg,
            self.show_in_taskbar,
            self.locked,
            self.fahrenheit,
            self.interval_ms,
            self.sensor_include.join(", "),
            self.sensor_exclude.join(", "),
            self.hidden_sensors.join(" | "),
            self.hide_stopped_fans,
            if self.horizontal { "horizontal" } else { "vertical" },
            self.all_temps,
        );
        let _ = std::fs::write(p, text);
    }

    /// Whether a temperature/fan sensor with this label should be displayed.
    pub fn shows_sensor(&self, label: &str) -> bool {
        let l = label.to_lowercase();
        (self.sensor_include.is_empty() || self.sensor_include.iter().any(|s| l.contains(s.as_str())))
            && !self.sensor_exclude.iter().any(|s| l.contains(s.as_str()))
            && !self.hidden_sensors.iter().any(|h| h == label)
    }
}
