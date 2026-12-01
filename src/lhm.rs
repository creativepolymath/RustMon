//! LibreHardwareMonitor via its built-in web server (LHM: Options > Remote Web Server > Run).
//!
//! LHM 0.9.6 removed its WMI provider, so `/data.json` from that web server is how other
//! programs read its sensors now. The JSON mirrors LHM's tree view:
//! Sensor > computer > hardware (> sub-hardware) > group ("Fans", "Temperatures") > sensor.
//! Plain std TCP + a tiny JSON parser; no extra dependencies.

use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream, UdpSocket};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use windows::core::PWSTR;
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};

use crate::sensors::{Kind, RawSensor};

/// What RustMon can tell about LibreHardwareMonitor on this machine.
#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub enum LhmState {
    #[default]
    NotRunning,
    /// Running, but its web server is switched off.
    WebServerOff,
    /// Running with the web server on, but data.json could not be read.
    Unreachable,
    Ok,
}

pub struct Lhm {
    pub state: LhmState,
    /// Address that last worked, tried first next time.
    addr: Option<SocketAddr>,
    next_probe: Option<Instant>,
}

impl Default for Lhm {
    fn default() -> Self {
        Self { state: LhmState::NotRunning, addr: None, next_probe: None }
    }
}

impl Lhm {
    pub fn read(&mut self) -> Option<Vec<RawSensor>> {
        // Fast path: the address that worked last time.
        if let Some(addr) = self.addr {
            if let Some(v) = fetch(addr).and_then(|b| parse_sensors(&b)) {
                self.state = LhmState::Ok;
                return Some(v);
            }
            self.addr = None;
        }
        // Otherwise look for LHM at most every few seconds; this checks processes and files.
        if self.next_probe.is_some_and(|t| Instant::now() < t) {
            return None;
        }
        self.next_probe = Some(Instant::now() + Duration::from_secs(5));

        let Some(exe) = lhm_exe() else {
            self.state = LhmState::NotRunning;
            return None;
        };
        // Always try the server: LHM only saves its settings file on exit, so the file can
        // say "off" while the web server is already running.
        let cfg = LhmConfig::load(&exe);
        for addr in cfg.candidates() {
            if let Some(v) = fetch(addr).and_then(|b| parse_sensors(&b)) {
                self.addr = Some(addr);
                self.state = LhmState::Ok;
                return Some(v);
            }
        }
        self.state = if cfg.web_server { LhmState::Unreachable } else { LhmState::WebServerOff };
        None
    }
}

// ---------------------------------------------------------------------------
// Finding LHM and its settings

/// Full path of a running LibreHardwareMonitor.exe. Works even though LHM runs elevated:
/// PROCESS_QUERY_LIMITED_INFORMATION is enough to read the image path.
fn lhm_exe() -> Option<PathBuf> {
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).ok()?;
        let mut e = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut pid = None;
        let mut ok = Process32FirstW(snap, &mut e).is_ok();
        while ok {
            let n = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
            if String::from_utf16_lossy(&e.szExeFile[..n]).eq_ignore_ascii_case("LibreHardwareMonitor.exe") {
                pid = Some(e.th32ProcessID);
                break;
            }
            ok = Process32NextW(snap, &mut e).is_ok();
        }
        let _ = CloseHandle(snap);
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid?).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let r = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len);
        let _ = CloseHandle(h);
        r.ok()?;
        Some(PathBuf::from(String::from_utf16_lossy(&buf[..len as usize])))
    }
}

struct LhmConfig {
    web_server: bool,
    ip: Option<IpAddr>,
    port: u16,
}

impl LhmConfig {
    /// Reads `LibreHardwareMonitor.config` next to the exe (a .NET appSettings file).
    fn load(exe: &std::path::Path) -> Self {
        Self::parse(&std::fs::read_to_string(exe.with_file_name("LibreHardwareMonitor.config")).unwrap_or_default())
    }

    fn parse(text: &str) -> Self {
        let get = |key: &str| {
            let needle = format!("key=\"{key}\"");
            let line = text.lines().find(|l| l.contains(&needle))?;
            let v = line.split("value=\"").nth(1)?;
            Some(v[..v.find('"')?].to_string())
        };
        // LHM saves the Options > Remote Web Server > Run tick as "runWebServerMenuItem"
        // (only once it has been ticked, and only when LHM exits normally).
        let on = |k: &str| get(k).is_some_and(|v| v.eq_ignore_ascii_case("true"));
        Self {
            web_server: on("runWebServerMenuItem") || on("runWebServer"),
            ip: get("listenerIp").and_then(|v| v.parse().ok()),
            port: get("listenerPort").and_then(|v| v.parse().ok()).unwrap_or(8085),
        }
    }

    /// Where to look: LHM's configured address, loopback, then this PC's main LAN address
    /// (LHM can bind to that instead of localhost).
    fn candidates(&self) -> Vec<SocketAddr> {
        let mut v: Vec<IpAddr> = Vec::new();
        v.extend(self.ip);
        v.push(IpAddr::V4(Ipv4Addr::LOCALHOST));
        // Connecting a UDP socket sends nothing; it only picks the outgoing interface.
        if let Some(ip) = UdpSocket::bind("0.0.0.0:0")
            .and_then(|s| s.connect("192.0.2.1:9").map(|_| s))
            .and_then(|s| s.local_addr())
            .ok()
            .map(|a| a.ip())
        {
            v.push(ip);
        }
        v.dedup();
        v.into_iter().filter(|ip| !ip.is_unspecified()).map(|ip| SocketAddr::new(ip, self.port)).collect()
    }
}

// ---------------------------------------------------------------------------
// HTTP

fn fetch(addr: SocketAddr) -> Option<Vec<u8>> {
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_millis(250)).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    s.set_write_timeout(Some(Duration::from_secs(1))).ok()?;
    let req = format!("GET /data.json HTTP/1.0\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    s.write_all(req.as_bytes()).ok()?;
    let mut buf = Vec::with_capacity(64 * 1024);
    s.read_to_end(&mut buf).ok()?;
    let split = buf.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = String::from_utf8_lossy(&buf[..split]).to_ascii_lowercase();
    if !head.lines().next().is_some_and(|l| l.contains(" 200")) {
        return None; // e.g. 401 when LHM's web authentication is on
    }
    let body = buf[split + 4..].to_vec();
    Some(if head.contains("transfer-encoding: chunked") { dechunk(&body)? } else { body })
}

fn dechunk(mut b: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let eol = b.windows(2).position(|w| w == b"\r\n")?;
        let size_str = std::str::from_utf8(&b[..eol]).ok()?;
        let size = usize::from_str_radix(size_str.split(';').next()?.trim(), 16).ok()?;
        b = &b[eol + 2..];
        if size == 0 {
            return Some(out);
        }
        out.extend_from_slice(b.get(..size)?);
        b = b.get(size + 2..)?;
    }
}

// ---------------------------------------------------------------------------
// data.json -> sensors

fn parse_sensors(body: &[u8]) -> Option<Vec<RawSensor>> {
    let root = Json::parse(body)?;
    let mut out = Vec::new();
    let mut path = Vec::new();
    walk(&root, &mut path, &mut out);
    Some(out)
}

fn walk<'a>(node: &'a Json, path: &mut Vec<&'a str>, out: &mut Vec<RawSensor>) {
    let text = node.get("Text").and_then(Json::as_str).unwrap_or("");
    if let Some(id) = node.get("SensorId").and_then(Json::as_str) {
        let ty = node.get("Type").and_then(Json::as_str).unwrap_or("");
        let is_fan = ty == "Fan" || id.contains("/fan/");
        let is_temp = ty == "Temperature" || id.contains("/temperature/");
        // "/gpu-amd/0/clock/0" "GPU Core" (same name for NVIDIA and Intel GPUs)
        let is_gpu_clock = (ty == "Clock" || id.contains("/clock/")) && id.starts_with("/gpu") && text == "GPU Core";
        // Fixed thresholds reported as temperatures (DIMM/NVMe limits), not readings.
        let lower = text.to_ascii_lowercase();
        let threshold = ["limit", "resolution", "warning temperature", "critical temperature"]
            .iter()
            .any(|w| lower.contains(w));
        let kind = if is_fan {
            Some(Kind::Fan)
        } else if is_temp && !threshold {
            Some(Kind::Temp)
        } else if is_gpu_clock {
            Some(Kind::GpuClock)
        } else {
            None
        };
        if let Some(kind) = kind {
            // RawValue is "38.0 °C" in invariant format (a number in some versions);
            // Value is the same text formatted with the user's locale.
            let raw = node.get("RawValue");
            let text_of = |j: Option<&Json>| j.and_then(Json::as_str).unwrap_or("").to_string();
            let unit_text = format!("{} {}", text_of(raw), text_of(node.get("Value")));
            let v = raw
                .and_then(|j| j.as_num().or_else(|| j.as_str().and_then(leading_number)))
                .or_else(|| node.get("Value").and_then(Json::as_str).and_then(leading_number));
            if let Some(mut v) = v {
                if kind == Kind::Temp && unit_text.contains("°F") {
                    v = (v - 32.0) / 1.8;
                }
                // path = [.., hardware, group]; the hardware is the group's parent.
                let hardware = path.len().checked_sub(2).map(|i| path[i]).unwrap_or("");
                out.push(RawSensor { id: id.to_string(), name: text.to_string(), hardware: hardware.to_string(), value: v as f32, kind });
            }
        }
    }
    if let Some(Json::Arr(children)) = node.get("Children") {
        path.push(text);
        for c in children {
            walk(c, path, out);
        }
        path.pop();
    }
}

/// "1,234 RPM" / "1,234.5" / "45,2 °C" -> number. LHM formats with the user's locale.
/// A comma is a thousands separator when a '.' is also present or when exactly three
/// digits follow it (fans are whole rpm, temperatures have one decimal); otherwise it is
/// the decimal separator.
fn leading_number(s: &str) -> Option<f64> {
    let t: String = s.trim().chars().take_while(|c| c.is_ascii_digit() || matches!(c, '.' | ',' | '-')).collect();
    let thousands = t.contains('.') || t.rsplit(',').next().is_some_and(|tail| t.contains(',') && tail.len() == 3);
    let t = if thousands { t.replace(',', "") } else { t.replace(',', ".") };
    t.parse().ok()
}

// ---------------------------------------------------------------------------
// Minimal JSON

enum Json {
    Null,
    Bool,
    Num(f64),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

impl Json {
    fn parse(b: &[u8]) -> Option<Json> {
        let b = b.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(b); // UTF-8 BOM
        let mut p = Parser { b, i: 0 };
        let v = p.value(0)?;
        Some(v)
    }
    fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Obj(kv) => kv.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
    fn as_str(&self) -> Option<&str> {
        match self {
            Json::Str(s) => Some(s),
            _ => None,
        }
    }
    fn as_num(&self) -> Option<f64> {
        match self {
            Json::Num(n) => Some(*n),
            Json::Str(s) => s.trim().parse().ok(),
            _ => None,
        }
    }
}

struct Parser<'a> {
    b: &'a [u8],
    i: usize,
}

impl Parser<'_> {
    fn ws(&mut self) {
        while self.i < self.b.len() && self.b[self.i].is_ascii_whitespace() {
            self.i += 1;
        }
    }
    fn eat(&mut self, c: u8) -> bool {
        self.ws();
        if self.b.get(self.i) == Some(&c) {
            self.i += 1;
            true
        } else {
            false
        }
    }
    fn value(&mut self, depth: usize) -> Option<Json> {
        if depth > 64 {
            return None;
        }
        self.ws();
        match *self.b.get(self.i)? {
            b'{' => {
                self.i += 1;
                let mut kv = Vec::new();
                if self.eat(b'}') {
                    return Some(Json::Obj(kv));
                }
                loop {
                    self.ws();
                    let k = self.string()?;
                    if !self.eat(b':') {
                        return None;
                    }
                    kv.push((k, self.value(depth + 1)?));
                    if self.eat(b',') {
                        continue;
                    }
                    return self.eat(b'}').then_some(Json::Obj(kv));
                }
            }
            b'[' => {
                self.i += 1;
                let mut v = Vec::new();
                if self.eat(b']') {
                    return Some(Json::Arr(v));
                }
                loop {
                    v.push(self.value(depth + 1)?);
                    if self.eat(b',') {
                        continue;
                    }
                    return self.eat(b']').then_some(Json::Arr(v));
                }
            }
            b'"' => self.string().map(Json::Str),
            b't' => self.word(b"true", Json::Bool),
            b'f' => self.word(b"false", Json::Bool),
            b'n' => self.word(b"null", Json::Null),
            _ => {
                let start = self.i;
                while self.i < self.b.len() && matches!(self.b[self.i], b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E') {
                    self.i += 1;
                }
                std::str::from_utf8(&self.b[start..self.i]).ok()?.parse().ok().map(Json::Num)
            }
        }
    }
    fn word(&mut self, w: &[u8], v: Json) -> Option<Json> {
        if self.b[self.i..].starts_with(w) {
            self.i += w.len();
            Some(v)
        } else {
            None
        }
    }
    fn string(&mut self) -> Option<String> {
        if self.b.get(self.i) != Some(&b'"') {
            return None;
        }
        self.i += 1;
        let mut out: Vec<u8> = Vec::new();
        loop {
            let c = *self.b.get(self.i)?;
            self.i += 1;
            match c {
                b'"' => return String::from_utf8(out).ok(),
                b'\\' => {
                    let e = *self.b.get(self.i)?;
                    self.i += 1;
                    match e {
                        b'n' => out.push(b'\n'),
                        b't' => out.push(b'\t'),
                        b'r' => out.push(b'\r'),
                        b'b' => out.push(8),
                        b'f' => out.push(12),
                        b'u' => {
                            let mut cp = self.hex4()?;
                            if (0xD800..0xDC00).contains(&cp) && self.b[self.i..].starts_with(b"\\u") {
                                self.i += 2;
                                let lo = self.hex4()?;
                                cp = 0x10000 + ((cp - 0xD800) << 10) + (lo.wrapping_sub(0xDC00) & 0x3FF);
                            }
                            let ch = char::from_u32(cp).unwrap_or('\u{FFFD}');
                            let mut tmp = [0u8; 4];
                            out.extend_from_slice(ch.encode_utf8(&mut tmp).as_bytes());
                        }
                        other => out.push(other), // \" \\ \/
                    }
                }
                _ => out.push(c),
            }
        }
    }
    fn hex4(&mut self) -> Option<u32> {
        let s = std::str::from_utf8(self.b.get(self.i..self.i + 4)?).ok()?;
        self.i += 4;
        u32::from_str_radix(s, 16).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_lhm_tree() {
        let json = r#"{"id":0,"Text":"Sensor","Children":[{"id":1,"Text":"PC","Children":[
            {"id":2,"Text":"Nuvoton NCT6798D","Children":[
                {"id":3,"Text":"Fans","Children":[
                    {"id":4,"Text":"Fan #1","Value":"1,234 RPM","SensorId":"/lpc/nct6798d/0/fan/0","Type":"Fan","Children":[]},
                    {"id":5,"Text":"Fan #2","Value":"0 RPM","SensorId":"/lpc/nct6798d/0/fan/1","Type":"Fan","Children":[]}]},
                {"id":6,"Text":"Temperatures","Children":[
                    {"id":7,"Text":"CPU Core","Value":"45,5 °C","SensorId":"/lpc/nct6798d/0/temperature/0","Type":"Temperature","Children":[]}]}]},
            {"id":8,"Text":"NVIDIA GeForce RTX 4070","Children":[
                {"id":9,"Text":"Fans","Children":[
                    {"id":10,"Text":"GPU Fan 1","Value":"980 RPM","RawValue":980.0,"SensorId":"/gpu-nvidia/0/fan/1","Type":"Fan","Children":[]}]},
                {"id":11,"Text":"Clocks","Children":[
                    {"id":12,"Text":"GPU Core","Value":"2,520.0 MHz","RawValue":"2520.0 MHz","SensorId":"/gpu-nvidia/0/clock/0","Type":"Clock","Children":[]},
                    {"id":13,"Text":"GPU Memory","Value":"10,501.0 MHz","SensorId":"/gpu-nvidia/0/clock/4","Type":"Clock","Children":[]}]}]}]}]}"#;
        let s = parse_sensors(json.as_bytes()).unwrap();
        assert_eq!(s.len(), 5);
        assert_eq!((s[0].name.as_str(), s[0].value, s[0].kind), ("Fan #1", 1234.0, Kind::Fan));
        assert_eq!(s[0].hardware, "Nuvoton NCT6798D");
        assert!((s[2].value - 45.5).abs() < 0.01 && s[2].kind == Kind::Temp);
        assert_eq!((s[3].hardware.as_str(), s[3].value), ("NVIDIA GeForce RTX 4070", 980.0));
        assert_eq!((s[4].kind, s[4].value), (Kind::GpuClock, 2520.0)); // "GPU Memory" ignored
        let d = crate::sensors::split_readings(s).unwrap();
        assert_eq!((d.temps.len(), d.fans.len(), d.gpu_mhz), (1, 3, Some(2520.0)));
    }

    #[test]
    fn reads_lhm_settings() {
        let on = LhmConfig::parse(
            "<appSettings>\n  <add key=\"runWebServerMenuItem\" value=\"true\" />\n  \
             <add key=\"listenerIp\" value=\"127.0.0.1\" />\n  <add key=\"listenerPort\" value=\"8086\" />\n</appSettings>",
        );
        assert!(on.web_server);
        assert_eq!((on.ip, on.port), (Some(IpAddr::V4(Ipv4Addr::LOCALHOST)), 8086));
        // As saved on this laptop: never ticked, so no key; "?" means "any address".
        let off = LhmConfig::parse("<add key=\"listenerIp\" value=\"?\" />\n<add key=\"listenerPort\" value=\"8085\" />");
        assert!(!off.web_server);
        assert_eq!((off.ip, off.port), (None, 8085));
    }

    #[test]
    fn numbers() {
        assert_eq!(leading_number("45,5 °C"), Some(45.5));
        assert_eq!(leading_number("45.5 °C"), Some(45.5));
        assert_eq!(leading_number("1,234 RPM"), Some(1234.0));
        assert_eq!(leading_number("1,234.5 RPM"), Some(1234.5));
        assert_eq!(leading_number("980 RPM"), Some(980.0));
    }

    #[test]
    fn dechunks() {
        assert_eq!(dechunk(b"4\r\nWiki\r\n5\r\npedia\r\n0\r\n\r\n").unwrap(), b"Wikipedia");
    }

    #[test]
    fn live_probe() {
        // Informational: what RustMon sees from the LHM running on this machine, if any.
        let mut l = Lhm::default();
        let r = l.read();
        println!("LHM state: {:?}, sensors: {}", l.state, r.map(|v| v.len()).unwrap_or(0));
        if let Some(exe) = lhm_exe() {
            let c = LhmConfig::load(&exe);
            println!("exe: {exe:?} web_server={} ip={:?} port={}", c.web_server, c.ip, c.port);
        }
    }
}
