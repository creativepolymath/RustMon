//! Sensor collection. Runs on a background thread and hands snapshots to the UI.
//!
//! Sources (no admin rights needed for any of them):
//!  * PDH performance counters: CPU (total + per core), GPU engine utilisation,
//!    ACPI thermal zones.
//!  * GlobalMemoryStatusEx: RAM.
//!  * GetIfTable2: network traffic on physical adapters.
//!  * HWiNFO shared memory, if HWiNFO is running with "Shared Memory Support" on.
//!  * LibreHardwareMonitor / OpenHardwareMonitor WMI, if one of them is running.
//!  * NVML (nvml.dll), if an NVIDIA driver is installed.
//!
//! Windows has no public API for CPU package temperatures, so those come from
//! HWiNFO or LibreHardwareMonitor (which ship the required kernel driver).

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::ptr::{null, null_mut, read_unaligned};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::names;
use windows::core::{s, w, BSTR, GUID, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HMODULE, HWND, LPARAM, LUID, WPARAM};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo, SetupDiGetClassDevsW, DIGCF_PRESENT, SP_DEVINFO_DATA,
};
use windows::Win32::Graphics::DXCore::*;
use windows::Win32::NetworkManagement::IpHelper::{FreeMibTable, GetIfTable2, MIB_IF_TABLE2};
use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
use windows::Win32::System::Com::*;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Memory::*;
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows::Win32::System::Variant::{VariantClear, VARIANT, VT_BSTR, VT_I4, VT_R4, VT_R8};
use windows::Win32::System::Wmi::*;
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

pub const WM_SENSORS: u32 = WM_APP + 1;

#[derive(Clone, Debug)]
pub struct Reading {
    pub label: String,
    /// Degrees Celsius for temperatures; rpm or percent for fans (see `unit`)
    pub value: f32,
    pub unit: &'static str,
    /// Temperatures: which group it belongs to and how good a stand-in for the whole
    /// device it is (0 headline, 1 other sensor, 2 embedded-controller reading).
    pub cat: Option<names::Cat>,
    pub rank: u8,
}

impl Reading {
    pub fn temp(label: String, value: f32, cat: Option<names::Cat>, rank: u8) -> Self {
        Self { label, value, unit: "C", cat, rank }
    }
    pub fn fan(label: String, value: f32, unit: &'static str) -> Self {
        Self { label, value, unit, cat: None, rank: 0 }
    }
}

/// One reading each for CPU, GPU, RAM, SSD and Board from the full temperature list.
pub fn summarize(temps: &[Reading]) -> Vec<Reading> {
    let cands: Vec<names::Candidate> = temps
        .iter()
        .filter_map(|r| Some(names::Candidate { cat: r.cat?, rank: r.rank, value: r.value }))
        .collect();
    // Spinning disks only: call it "Drive" rather than "SSD".
    let storage = if temps.iter().any(|r| r.cat == Some(names::Cat::Storage) && r.label.starts_with("Drive")) {
        "Drive"
    } else {
        "SSD"
    };
    names::summarize(&cands, storage)
        .into_iter()
        .map(|(label, v)| Reading::temp(label, v, None, 0))
        .collect()
}

#[derive(Clone, Default)]
pub struct Snapshot {
    pub cpu: f32,
    /// Current CPU speed in MHz (what Task Manager calls "Speed")
    pub cpu_mhz: Option<f32>,
    /// GPU core clock in MHz (needs HWiNFO, LHM or an NVIDIA driver)
    pub gpu_mhz: Option<f32>,
    pub cores: Vec<f32>,
    pub gpu: Option<f32>,
    /// NPU utilisation, None when the machine has no NPU
    pub npu: Option<f32>,
    pub mem_used: u64,
    pub mem_total: u64,
    /// Bytes per second, summed over physical adapters
    pub net_rx: f32,
    pub net_tx: f32,
    /// Every temperature / fan sensor found; the UI decides which to show.
    /// One reading each for CPU, GPU, RAM, SSD, Board (the default view).
    pub temp_summary: Vec<Reading>,
    pub temps: Vec<Reading>,
    pub fans: Vec<Reading>,
    pub source: &'static str,
    /// What RustMon can tell about LibreHardwareMonitor (drives the on-screen hint).
    pub lhm: crate::lhm::LhmState,
    /// True when a source that can read fans (HWiNFO / LHM / NVML) is active.
    pub fan_capable: bool,
}

/// Sensor thread. Set `rescan` to force every source to be probed again right away.
pub fn run(shared: Arc<Mutex<Option<Snapshot>>>, hwnd: isize, interval_ms: u32, rescan: Arc<AtomicBool>) {
    let mut sampler = Sampler::new();
    let interval = Duration::from_millis(interval_ms as u64);
    // Rate counters need two samples spaced apart before they mean anything.
    std::thread::sleep(Duration::from_millis(400));
    loop {
        let t0 = Instant::now();
        if rescan.swap(false, Ordering::Relaxed) {
            sampler.rescan();
        }
        let snap = sampler.sample();
        *shared.lock().unwrap() = Some(snap);
        let posted = unsafe {
            PostMessageW(Some(HWND(hwnd as *mut c_void)), WM_SENSORS, WPARAM(0), LPARAM(0))
        };
        if posted.is_err() {
            break; // window is gone
        }
        // Sleep in small steps so a rescan request is picked up quickly.
        while t0.elapsed() < interval && !rescan.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(50).min(interval.saturating_sub(t0.elapsed())));
        }
    }
}

struct Sampler {
    pdh: Option<Pdh>,
    wmi: Wmi,
    lhm: crate::lhm::Lhm,
    nvml: Option<Nvml>,
    net: Net,
    adapters: Adapters,
    npu_seen: bool,
}

impl Sampler {
    fn new() -> Self {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        let mut net = Net::default();
        net.rates(); // prime the byte counters
        Self { pdh: Pdh::new(), wmi: Wmi::default(), lhm: Default::default(), nvml: Nvml::load(), net, adapters: Adapters::discover(), npu_seen: false }
    }

    /// Drop cached connections so the next sample probes every source from scratch.
    fn rescan(&mut self) {
        self.wmi = Wmi::default();
        self.lhm = Default::default();
        self.adapters = Adapters::discover();
        if self.nvml.is_none() {
            self.nvml = Nvml::load();
        }
    }

    fn sample(&mut self) -> Snapshot {
        let mut s = Snapshot::default();

        let mut acpi = Vec::new();
        if let Some(p) = self.pdh.as_mut() {
            p.collect();
            s.cpu = p.cpu_total();
            s.cpu_mhz = p.cpu_mhz();
            s.cores = p.cores();
            (s.gpu, s.npu) = p.accelerators(&self.adapters);
            // Keep the NPU chart once seen so the window does not jump in height.
            if s.npu.is_some() {
                self.npu_seen = true;
            } else if self.npu_seen {
                s.npu = Some(0.0);
            }
            acpi = p.thermal_zones();
        }

        unsafe {
            let mut m = MEMORYSTATUSEX {
                dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
                ..Default::default()
            };
            if GlobalMemoryStatusEx(&mut m).is_ok() {
                s.mem_total = m.ullTotalPhys;
                s.mem_used = m.ullTotalPhys - m.ullAvailPhys;
            }
        }

        (s.net_rx, s.net_tx) = self.net.rates();

        // Rich sources first (they see motherboard/CPU/GPU/drive sensors and fans);
        // fall back to what Windows exposes on its own.
        let hwinfo = read_hwinfo();
        let lhm_web = if hwinfo.is_some() { None } else { self.lhm.read().and_then(split_readings) };
        s.lhm = self.lhm.state;
        let nvml = self.nvml.as_ref().map(|n| n.read());
        let rich = if let Some(d) = hwinfo {
            Some((d, "HWiNFO"))
        } else if let Some(d) = lhm_web {
            Some((d, "LHM")) // LHM 0.9.6+ (web server)
        } else {
            self.wmi.read().map(|d| (d, self.wmi.name)) // older LHM / OpenHardwareMonitor
        };
        match rich {
            Some((d, name)) => {
                (s.temps, s.fans, s.source, s.fan_capable) = (d.temps, d.fans, name, true);
                s.gpu_mhz = d.gpu_mhz;
            }
            None => {
                s.temps = acpi;
                s.source = "ACPI";
                if let Some(d) = nvml.as_ref() {
                    s.temps.extend(d.temps.iter().cloned());
                    s.fans = d.fans.clone();
                    s.source = "ACPI+NVML";
                    s.fan_capable = true;
                }
            }
        }
        s.temp_summary = summarize(&s.temps);
        // NVIDIA's own clock reading needs nothing else running.
        if s.gpu_mhz.is_none() {
            s.gpu_mhz = nvml.and_then(|d| d.gpu_mhz);
        }
        s
    }
}

// ---------------------------------------------------------------------------
// PDH (declared by hand; the signatures are tiny and stable)

#[repr(C)]
struct PdhFmtValue {
    cstatus: u32,
    value: f64, // union; we always ask for PDH_FMT_DOUBLE
}

#[repr(C)]
struct PdhFmtItem {
    name: *const u16,
    value: PdhFmtValue,
}

#[link(name = "pdh")]
extern "system" {
    fn PdhOpenQueryW(src: *const u16, user: usize, query: *mut isize) -> u32;
    fn PdhAddEnglishCounterW(query: isize, path: *const u16, user: usize, counter: *mut isize) -> u32;
    fn PdhCollectQueryData(query: isize) -> u32;
    fn PdhGetFormattedCounterArrayW(
        counter: isize,
        fmt: u32,
        size: *mut u32,
        count: *mut u32,
        items: *mut PdhFmtItem,
    ) -> u32;
    fn PdhCloseQuery(query: isize) -> u32;
}

const PDH_FMT_DOUBLE: u32 = 0x0000_0200;
const PDH_FMT_NOCAP100: u32 = 0x0000_8000;
const PDH_MORE_DATA: u32 = 0x8000_07D2;

struct Pdh {
    query: isize,
    cpu_total: Option<isize>,
    /// (base frequency MHz, % of base the CPU is running at now)
    cpu_freq: Option<(isize, isize)>,
    cores: Option<isize>,
    gpu: Option<isize>,
    thermal: Option<(isize, bool)>, // (counter, high precision = tenths of Kelvin)
    buf: Vec<u64>,
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

unsafe fn from_wide(p: *const u16) -> String {
    if p.is_null() {
        return String::new();
    }
    let mut n = 0;
    while *p.add(n) != 0 {
        n += 1;
    }
    String::from_utf16_lossy(std::slice::from_raw_parts(p, n))
}

impl Pdh {
    fn new() -> Option<Self> {
        let mut q = 0isize;
        if unsafe { PdhOpenQueryW(null(), 0, &mut q) } != 0 {
            return None;
        }
        let mut p = Pdh { query: q, cpu_total: None, cpu_freq: None, cores: None, gpu: None, thermal: None, buf: Vec::new() };
        // "% Processor Utility" matches Task Manager; older systems only have "% Processor Time".
        p.cpu_total = p
            .add("\\Processor Information(_Total)\\% Processor Utility")
            .or_else(|| p.add("\\Processor(_Total)\\% Processor Time"));
        p.cores = p.add("\\Processor(*)\\% Processor Time");
        // Task Manager's "Speed": base frequency x current performance (can exceed 100% with boost).
        p.cpu_freq = p
            .add("\\Processor Information(_Total)\\Processor Frequency")
            .zip(p.add("\\Processor Information(_Total)\\% Processor Performance"));
        p.gpu = p.add("\\GPU Engine(*)\\Utilization Percentage");
        p.thermal = p
            .add("\\Thermal Zone Information(*)\\High Precision Temperature")
            .map(|c| (c, true))
            .or_else(|| p.add("\\Thermal Zone Information(*)\\Temperature").map(|c| (c, false)));
        p.collect();
        Some(p)
    }

    fn add(&self, path: &str) -> Option<isize> {
        let mut c = 0isize;
        let w = wide(path);
        (unsafe { PdhAddEnglishCounterW(self.query, w.as_ptr(), 0, &mut c) } == 0).then_some(c)
    }

    fn collect(&self) {
        unsafe { PdhCollectQueryData(self.query) };
    }

    fn array(&mut self, counter: isize, fmt: u32) -> Vec<(String, f64)> {
        let mut out = Vec::new();
        for _ in 0..3 {
            let mut size = (self.buf.len() * 8) as u32;
            let mut count = 0u32;
            let ptr = if self.buf.is_empty() { null_mut() } else { self.buf.as_mut_ptr() as *mut PdhFmtItem };
            let r = unsafe { PdhGetFormattedCounterArrayW(counter, fmt | PDH_FMT_DOUBLE, &mut size, &mut count, ptr) };
            if r == PDH_MORE_DATA {
                self.buf = vec![0u64; (size as usize).div_ceil(8) + 64];
                continue;
            }
            if r != 0 {
                return out;
            }
            let items = unsafe { std::slice::from_raw_parts(ptr, count as usize) };
            for it in items {
                // PDH_CSTATUS_VALID_DATA = 0, PDH_CSTATUS_NEW_DATA = 1
                if it.value.cstatus <= 1 {
                    out.push((unsafe { from_wide(it.name) }, it.value.value));
                }
            }
            return out;
        }
        out
    }

    fn cpu_mhz(&mut self) -> Option<f32> {
        let (freq, perf) = self.cpu_freq?;
        let base = self.array(freq, 0).first()?.1;
        let pct = self.array(perf, PDH_FMT_NOCAP100).first()?.1;
        (base > 0.0).then(|| (base * pct / 100.0) as f32)
    }

    fn cpu_total(&mut self) -> f32 {
        match self.cpu_total {
            Some(c) => self.array(c, 0).first().map(|x| x.1 as f32).unwrap_or(0.0),
            None => 0.0,
        }
    }

    fn cores(&mut self) -> Vec<f32> {
        let Some(c) = self.cores else { return Vec::new() };
        let mut v: Vec<(u32, f32)> = self
            .array(c, 0)
            .into_iter()
            .filter_map(|(n, x)| n.parse::<u32>().ok().map(|i| (i, x as f32)))
            .collect();
        v.sort_by_key(|x| x.0);
        v.into_iter().map(|x| x.1).collect()
    }

    /// GPU and NPU utilisation from the "GPU Engine" counters, which cover every WDDM/MCDM
    /// adapter (NPUs included). Task-Manager style: per engine, sum over processes; per adapter,
    /// take the busiest engine. Returns (busiest GPU, busiest NPU or None if there is no NPU).
    fn accelerators(&mut self, ad: &Adapters) -> (Option<f32>, Option<f32>) {
        let Some(c) = self.gpu else { return (None, None) };
        let mut per_engine: HashMap<(String, String), f64> = HashMap::new();
        let mut only_compute: HashMap<String, bool> = HashMap::new();
        for (name, v) in self.array(c, PDH_FMT_NOCAP100) {
            // pid_1234_luid_0x00000000_0x0000D1F2_phys_0_eng_3_engtype_3D
            let name = name.to_lowercase();
            let (Some(l), Some(p), Some(e)) = (name.find("luid_"), name.find("_phys"), name.find("_engtype_")) else {
                continue;
            };
            let luid = name[l + 5..p].to_string();
            let engtype = &name[e + 9..];
            *only_compute.entry(luid.clone()).or_insert(true) &= engtype.starts_with("compute");
            *per_engine.entry((luid, name[p..e].to_string())).or_default() += v;
        }
        let mut per_adapter: HashMap<&str, f64> = HashMap::new();
        for ((luid, _), v) in &per_engine {
            let e = per_adapter.entry(luid.as_str()).or_default();
            *e = e.max(*v);
        }
        let (mut gpu, mut npu) = (0.0f64, None::<f64>);
        for (luid, v) in &per_adapter {
            if ad.software.contains(*luid) {
                continue; // Microsoft Basic Render Driver: CPU work, not GPU
            }
            let is_gpu = ad.gpus.contains(*luid);
            // AMD's NPU isn't visible to DXCore at all; Intel/Qualcomm NPUs show up as ML-only.
            let is_npu = !is_gpu && (ad.ml_only.contains(*luid) || only_compute.get(*luid).copied().unwrap_or(false));
            if is_npu {
                npu = Some(npu.unwrap_or(0.0).max(*v));
            } else {
                gpu = gpu.max(*v);
            }
        }
        // An idle NPU that no process has opened has no counter instances at all.
        if npu.is_none() && ad.npu_device {
            npu = Some(0.0);
        }
        let pct = |v: f64| v.clamp(0.0, 100.0) as f32;
        (Some(pct(gpu)), npu.map(pct))
    }

    fn thermal_zones(&mut self) -> Vec<Reading> {
        let Some((c, hp)) = self.thermal else { return Vec::new() };
        let mut v: Vec<Reading> = self
            .array(c, 0)
            .into_iter()
            .filter_map(|(name, k)| {
                let kelvin = if hp { k / 10.0 } else { k };
                let c = (kelvin - 273.15) as f32;
                // \_TZ.TZ00 -> TZ00
                let label = name.rsplit(['.', '\\']).next().unwrap_or(&name).to_uppercase();
                // Same naming as everything else: "Thermal Zone 0"
                let named = names::classify("", "", &format!("Zone {label}"), Kind::Temp);
                let label = names::finalize(&[named]).remove(0);
                (c > -50.0 && c < 150.0).then(|| Reading::temp(label, c, Some(names::Cat::Board), 1))
            })
            .collect();
        v.sort_by(|a, b| a.label.cmp(&b.label));
        v
    }
}

impl Drop for Pdh {
    fn drop(&mut self) {
        unsafe { PdhCloseQuery(self.query) };
    }
}

// ---------------------------------------------------------------------------
// HWiNFO shared memory (HWiNFO_SENSORS_SHARED_MEM2, #pragma pack(1))

fn read_hwinfo() -> Option<HwData> {
    unsafe {
        let h = OpenFileMappingW(FILE_MAP_READ.0, false, w!("Global\\HWiNFO_SENS_SM2")).ok()?;
        let view = MapViewOfFile(h, FILE_MAP_READ, 0, 0, 0);
        let result = if view.Value.is_null() { None } else { parse_hwinfo(view.Value as *const u8) };
        if !view.Value.is_null() {
            let _ = UnmapViewOfFile(view);
        }
        let _ = CloseHandle(h);
        result
    }
}

unsafe fn parse_hwinfo(base: *const u8) -> Option<HwData> {
    let u32_at = |off: usize| read_unaligned(base.add(off) as *const u32);
    let sig = u32_at(0);
    if sig != 0x4857_6953 && sig != 0x5369_5748 {
        return None; // not "HWiS" (HWiNFO writes "DEAD" when it stops)
    }
    let off_reading = u32_at(32) as usize;
    let size_reading = u32_at(36) as usize;
    let num_reading = u32_at(40) as usize;
    if size_reading < 316 || num_reading > 20_000 {
        return None;
    }
    let cstr = |p: *const u8, max: usize| {
        let bytes = std::slice::from_raw_parts(p, max);
        let n = bytes.iter().position(|&b| b == 0).unwrap_or(max);
        String::from_utf8_lossy(&bytes[..n]).into_owned()
    };
    let mut d = HwData::default();
    for i in 0..num_reading {
        let r = base.add(off_reading + i * size_reading);
        let kind = read_unaligned(r as *const u32); // 1 = temperature, 3 = fan, 6 = clock
        if !matches!(kind, 1 | 3 | 6) {
            continue;
        }
        let label = cstr(r.add(140), 128); // user label
        let unit = std::slice::from_raw_parts(r.add(268), 16);
        let value = read_unaligned(r.add(284) as *const f64) as f32;
        match kind {
            1 => {
                let f = unit.iter().take_while(|&&b| b != 0).any(|&b| b == b'F');
                let c = if f { (value - 32.0) / 1.8 } else { value };
                let cat = names::category_from_label(&label);
                d.temps.push(Reading::temp(label, c, cat, 1));
            }
            3 => d.fans.push(Reading::fan(label, value, "rpm")),
            _ if label.to_ascii_lowercase().starts_with("gpu clock") => {
                d.gpu_mhz = Some(d.gpu_mhz.unwrap_or(0.0).max(value));
            }
            _ => {}
        }
    }
    d.has_sensors().then_some(d)
}

// ---------------------------------------------------------------------------
// LibreHardwareMonitor / OpenHardwareMonitor WMI

#[derive(Default)]
struct Wmi {
    svc: Option<IWbemServices>,
    name: &'static str,
    last_try: Option<Instant>,
    hw_names: HashMap<String, String>,
}

const WMI_NAMESPACES: [(&str, &str); 2] = [
    ("ROOT\\LibreHardwareMonitor", "LHM (WMI)"),
    ("ROOT\\OpenHardwareMonitor", "OHM (WMI)"),
];

impl Wmi {
    fn read(&mut self) -> Option<HwData> {
        if self.svc.is_none() {
            if self.last_try.is_some_and(|t| t.elapsed() < Duration::from_secs(10)) {
                return None;
            }
            self.last_try = Some(Instant::now());
            self.connect();
        }
        let svc = self.svc.clone()?;
        match self.query(&svc) {
            Some(x) => Some(x),
            None => {
                self.svc = None; // monitor app closed; retry later
                None
            }
        }
    }

    fn connect(&mut self) {
        unsafe {
            let _ = CoInitializeSecurity(
                None,
                -1,
                None,
                None,
                RPC_C_AUTHN_LEVEL_DEFAULT,
                RPC_C_IMP_LEVEL_IMPERSONATE,
                None,
                EOAC_NONE,
                None,
            );
            let Ok(loc) = CoCreateInstance::<_, IWbemLocator>(&WbemLocator, None, CLSCTX_INPROC_SERVER) else {
                return;
            };
            for (ns, name) in WMI_NAMESPACES {
                if let Ok(svc) =
                    loc.ConnectServer(&BSTR::from(ns), &BSTR::new(), &BSTR::new(), &BSTR::new(), 0, &BSTR::new(), None)
                {
                    self.hw_names = wmi_rows(&svc, "SELECT Identifier, Name FROM Hardware", &["Identifier", "Name"])
                        .unwrap_or_default()
                        .into_iter()
                        .filter_map(|r| Some((r[0].as_str()?.to_string(), r[1].as_str()?.to_string())))
                        .collect();
                    self.svc = Some(svc);
                    self.name = name;
                    return;
                }
            }
        }
    }

    fn query(&self, svc: &IWbemServices) -> Option<HwData> {
        let rows = wmi_rows(
            svc,
            "SELECT Name, Value, Parent, SensorType, Identifier FROM Sensor \
             WHERE SensorType='Temperature' OR SensorType='Fan' OR SensorType='Clock'",
            &["Name", "Value", "Parent", "SensorType", "Identifier"],
        )?;
        let items: Vec<RawSensor> = rows
            .into_iter()
            .filter_map(|r| {
                let name = r[0].as_str()?.to_string();
                let parent = r[2].as_str().unwrap_or("");
                let kind = match r[3].as_str()? {
                    "Fan" => Kind::Fan,
                    "Temperature" => Kind::Temp,
                    "Clock" if parent.starts_with("/gpu") && name == "GPU Core" => Kind::GpuClock,
                    _ => return None,
                };
                Some(RawSensor {
                    id: r[4].as_str().unwrap_or("").to_string(),
                    name,
                    hardware: self.hw_names.get(parent).cloned().unwrap_or_default(),
                    value: r[1].as_num()? as f32,
                    kind,
                })
            })
            .collect();
        // A monitor app that exposes nothing (e.g. not elevated) shouldn't hide the ACPI fallback.
        split_readings(items)
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Kind {
    Temp,
    Fan,
    /// A GPU's core/graphics clock (MHz)
    GpuClock,
}

/// One reading from a hardware-monitor app, before labelling.
pub struct RawSensor {
    /// LHM sensor id, e.g. "/nvme/0/temperature/1" ("" when the source has none)
    pub id: String,
    pub name: String,
    /// Device the sensor belongs to (e.g. "AMD Ryzen 9 7950X", "Nuvoton NCT6798D")
    pub hardware: String,
    /// °C for temperatures, rpm for fans, MHz for clocks
    pub value: f32,
    pub kind: Kind,
}

/// What a hardware-monitor source (HWiNFO, LHM, NVML) contributes to a snapshot.
#[derive(Default)]
pub struct HwData {
    pub temps: Vec<Reading>,
    pub fans: Vec<Reading>,
    /// Busiest GPU's core clock in MHz
    pub gpu_mhz: Option<f32>,
}

impl HwData {
    fn has_sensors(&self) -> bool {
        !self.temps.is_empty() || !self.fans.is_empty()
    }
}

/// Sort into temperatures and fans. Names like "Temperature" or "Fan #1" repeat across
/// devices, so those get the device name as a prefix. None if there are no temps/fans.
pub fn split_readings(items: Vec<RawSensor>) -> Option<HwData> {
    let mut d = HwData::default();
    for kind in [Kind::Temp, Kind::Fan] {
        // Consistent names (see names.rs), listed CPU, GPU, RAM, storage, board.
        let mut rows: Vec<(&RawSensor, names::Named)> = items
            .iter()
            .filter(|it| it.kind == kind)
            .map(|it| (it, names::classify(&it.id, &it.hardware, &it.name, it.kind)))
            .collect();
        // Within a group, the device's own sensors come before embedded-controller readings.
        let ec = |it: &RawSensor| it.id.starts_with("/lpc/ec/");
        rows.sort_by(|a, b| {
            a.1.cat.cmp(&b.1.cat).then(ec(a.0).cmp(&ec(b.0))).then_with(|| names::natural_cmp(&a.0.id, &b.0.id))
        });
        let (sensors, named): (Vec<&RawSensor>, Vec<names::Named>) = rows.into_iter().unzip();
        let labels = names::finalize(&named);
        for ((it, n), label) in sensors.into_iter().zip(&named).zip(labels) {
            match kind {
                Kind::Fan => d.fans.push(Reading::fan(label, it.value, "rpm")),
                _ => {
                    let rank = if ec(it) { 2 } else if n.part.is_empty() { 0 } else { 1 };
                    let cat = (n.cat != names::Cat::Other).then_some(n.cat);
                    d.temps.push(Reading::temp(label, it.value, cat, rank));
                }
            }
        }
    }
    for it in items.iter().filter(|it| it.kind == Kind::GpuClock) {
        d.gpu_mhz = Some(d.gpu_mhz.unwrap_or(0.0).max(it.value));
    }
    d.has_sensors().then_some(d)
}

enum WVal {
    Str(String),
    Num(f64),
    None,
}

impl WVal {
    fn as_str(&self) -> Option<&str> {
        match self {
            WVal::Str(s) => Some(s),
            _ => None,
        }
    }
    fn as_num(&self) -> Option<f64> {
        match self {
            WVal::Num(n) => Some(*n),
            _ => None,
        }
    }
}

fn wmi_rows(svc: &IWbemServices, wql: &str, cols: &[&str]) -> Option<Vec<Vec<WVal>>> {
    unsafe {
        let en = svc
            .ExecQuery(
                &BSTR::from("WQL"),
                &BSTR::from(wql),
                WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY,
                None,
            )
            .ok()?;
        let col_w: Vec<Vec<u16>> = cols.iter().map(|c| wide(c)).collect();
        let mut out = Vec::new();
        loop {
            let mut objs = [None];
            let mut n = 0u32;
            let hr = en.Next(WBEM_INFINITE, &mut objs, &mut n);
            if hr.is_err() {
                return None;
            }
            if n == 0 {
                break;
            }
            let Some(obj) = objs[0].take() else { break };
            let row = col_w
                .iter()
                .map(|c| {
                    let mut v = VARIANT::default();
                    if obj.Get(PCWSTR(c.as_ptr()), 0, &mut v, None, None).is_err() {
                        return WVal::None;
                    }
                    let inner = &v.Anonymous.Anonymous;
                    let out = match inner.vt {
                        VT_BSTR => WVal::Str(inner.Anonymous.bstrVal.to_string()),
                        VT_R4 => WVal::Num(inner.Anonymous.fltVal as f64),
                        VT_R8 => WVal::Num(inner.Anonymous.dblVal),
                        VT_I4 => WVal::Num(inner.Anonymous.lVal as f64),
                        _ => WVal::None,
                    };
                    let _ = VariantClear(&mut v);
                    out
                })
                .collect();
            out.push(row);
        }
        Some(out)
    }
}

// ---------------------------------------------------------------------------
// NVML (NVIDIA GPUs), loaded dynamically so nothing breaks without it

type NvmlDevice = *mut c_void;
type FnInit = unsafe extern "C" fn() -> i32;
type FnCount = unsafe extern "C" fn(*mut u32) -> i32;
type FnHandle = unsafe extern "C" fn(u32, *mut NvmlDevice) -> i32;
type FnName = unsafe extern "C" fn(NvmlDevice, *mut u8, u32) -> i32;
type FnTemp = unsafe extern "C" fn(NvmlDevice, u32, *mut u32) -> i32;
type FnFan = unsafe extern "C" fn(NvmlDevice, *mut u32) -> i32;
type FnClock = unsafe extern "C" fn(NvmlDevice, u32, *mut u32) -> i32;

struct Nvml {
    get_temp: FnTemp,
    get_fan: Option<FnFan>,
    get_clock: Option<FnClock>,
    devices: Vec<(String, NvmlDevice)>,
    _lib: HMODULE,
}

// NVML handles are process-global and thread-safe.
unsafe impl Send for Nvml {}

impl Nvml {
    fn load() -> Option<Self> {
        unsafe {
            let lib = LoadLibraryW(w!("nvml.dll"))
                .or_else(|_| LoadLibraryW(w!(r"C:\Program Files\NVIDIA Corporation\NVSMI\nvml.dll")))
                .ok()?;
            macro_rules! sym {
                ($name:expr, $t:ty) => {
                    std::mem::transmute::<_, $t>(GetProcAddress(lib, $name)?)
                };
            }
            let init: FnInit = sym!(s!("nvmlInit_v2"), FnInit);
            let count: FnCount = sym!(s!("nvmlDeviceGetCount_v2"), FnCount);
            let handle: FnHandle = sym!(s!("nvmlDeviceGetHandleByIndex_v2"), FnHandle);
            let name: FnName = sym!(s!("nvmlDeviceGetName"), FnName);
            let get_temp: FnTemp = sym!(s!("nvmlDeviceGetTemperature"), FnTemp);
            // Optional: older drivers may lack it, and fanless cards return an error per call.
            let get_fan: Option<FnFan> = GetProcAddress(lib, s!("nvmlDeviceGetFanSpeed")).map(|p| std::mem::transmute::<_, FnFan>(p));
            let get_clock: Option<FnClock> =
                GetProcAddress(lib, s!("nvmlDeviceGetClockInfo")).map(|p| std::mem::transmute::<_, FnClock>(p));
            if init() != 0 {
                return None;
            }
            let mut n = 0u32;
            if count(&mut n) != 0 || n == 0 {
                return None;
            }
            let mut devices = Vec::new();
            for i in 0..n {
                let mut d: NvmlDevice = null_mut();
                if handle(i, &mut d) != 0 {
                    continue;
                }
                let mut buf = [0u8; 96];
                let label = if name(d, buf.as_mut_ptr(), buf.len() as u32) == 0 {
                    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
                    String::from_utf8_lossy(&buf[..end]).replace("NVIDIA GeForce ", "").replace("NVIDIA ", "")
                } else {
                    format!("GPU {i}")
                };
                devices.push((label, d));
            }
            Some(Self { get_temp, get_fan, get_clock, devices, _lib: lib })
        }
    }

    fn read(&self) -> HwData {
        let mut out = HwData::default();
        let several = self.devices.len() > 1;
        for (i, (_, d)) in self.devices.iter().enumerate() {
            // Same naming as everything else: "GPU" / "GPU Fan", numbered with several cards.
            let gpu = if several { format!("GPU {}", i + 1) } else { "GPU".to_string() };
            let mut v = 0u32;
            if unsafe { (self.get_temp)(*d, 0, &mut v) } == 0 {
                out.temps.push(Reading::temp(gpu.clone(), v as f32, Some(names::Cat::Gpu), 0));
            }
            if let Some(get_fan) = self.get_fan {
                if unsafe { get_fan(*d, &mut v) } == 0 {
                    out.fans.push(Reading::fan(format!("{gpu} Fan"), v as f32, "%"));
                }
            }
            // NVML_CLOCK_GRAPHICS = 0
            if let Some(get_clock) = self.get_clock {
                if unsafe { get_clock(*d, 0, &mut v) } == 0 && v > 0 {
                    out.gpu_mhz = Some(out.gpu_mhz.unwrap_or(0.0).max(v as f32));
                }
            }
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Network traffic: byte counters of physical, connected adapters.
// Virtual adapters (Hyper-V/WSL/VPN) and filter-driver duplicates are skipped so
// the same traffic isn't counted twice.

#[derive(Default)]
struct Net {
    last: Option<(u64, u64, Instant)>,
}

impl Net {
    /// (received, sent) in bytes/second since the previous call.
    fn rates(&mut self) -> (f32, f32) {
        let Some((rx, tx)) = Self::totals() else { return (0.0, 0.0) };
        let now = Instant::now();
        let out = match self.last {
            Some((prx, ptx, t)) => {
                let dt = now.duration_since(t).as_secs_f32().max(0.001);
                // saturating_sub: an adapter going away makes the totals drop
                (rx.saturating_sub(prx) as f32 / dt, tx.saturating_sub(ptx) as f32 / dt)
            }
            None => (0.0, 0.0),
        };
        self.last = Some((rx, tx, now));
        out
    }

    fn totals() -> Option<(u64, u64)> {
        unsafe {
            let mut table: *mut MIB_IF_TABLE2 = null_mut();
            if GetIfTable2(&mut table).0 != 0 || table.is_null() {
                return None;
            }
            let t = &*table;
            let rows = std::slice::from_raw_parts(t.Table.as_ptr(), t.NumEntries as usize);
            let (mut rx, mut tx) = (0u64, 0u64);
            for r in rows {
                let flags = r.InterfaceAndOperStatusFlags._bitfield;
                let hardware = flags & 0x1 != 0;
                let filter = flags & 0x2 != 0;
                if hardware && !filter && r.OperStatus == IfOperStatusUp {
                    rx += r.InOctets;
                    tx += r.OutOctets;
                }
            }
            FreeMibTable(table as *const c_void);
            Some((rx, tx))
        }
    }
}

// ---------------------------------------------------------------------------
// Adapter classification for the GPU Engine counters (keys formatted like the counter
// instances: "0x00000000_0x00014d87").

/// DXCORE_ADAPTER_ATTRIBUTE_D3D12_GENERIC_ML (dxcore_interface.h); not in the windows crate yet.
const DXCORE_ATTR_GENERIC_ML: GUID = GUID::from_u128(0xb71b0d41_1088_422f_a27c_0250b7d3a988);
/// GUID_DEVCLASS_COMPUTEACCELERATOR: the Device Manager class NPUs are installed under.
const DEVCLASS_COMPUTE_ACCELERATOR: GUID = GUID::from_u128(0xf01a9d53_3ff6_48d2_9f97_c8a7004be10c);

#[derive(Default, Debug)]
struct Adapters {
    /// Hardware graphics adapters
    gpus: HashSet<String>,
    /// Software renderers (Microsoft Basic Render Driver)
    software: HashSet<String>,
    /// ML-capable adapters without graphics (Intel / Qualcomm NPUs)
    ml_only: HashSet<String>,
    /// A device of class "Compute Accelerator" is present
    npu_device: bool,
}

impl Adapters {
    fn discover() -> Self {
        let mut ad = Adapters { npu_device: compute_accelerator_present(), ..Default::default() };
        unsafe {
            let Ok(factory) = DXCoreCreateAdapterFactory::<IDXCoreAdapterFactory>() else { return ad };
            for attr in [DXCORE_ADAPTER_ATTRIBUTE_D3D12_GRAPHICS, DXCORE_ADAPTER_ATTRIBUTE_D3D11_GRAPHICS, DXCORE_ATTR_GENERIC_ML] {
                let Ok(list) = factory.CreateAdapterList::<IDXCoreAdapterList>(&[attr]) else { continue };
                for i in 0..list.GetAdapterCount() {
                    let Ok(a) = list.GetAdapter::<IDXCoreAdapter>(i) else { continue };
                    let mut luid = LUID::default();
                    if a.GetProperty(InstanceLuid, std::mem::size_of::<LUID>(), &mut luid as *mut LUID as *mut c_void).is_err() {
                        continue;
                    }
                    let key = format!("0x{:08x}_0x{:08x}", luid.HighPart as u32, luid.LowPart);
                    let mut hw = 1u8;
                    let _ = a.GetProperty(IsHardware, 1, &mut hw as *mut u8 as *mut c_void);
                    let graphics = a.IsAttributeSupported(&DXCORE_ADAPTER_ATTRIBUTE_D3D12_GRAPHICS)
                        || a.IsAttributeSupported(&DXCORE_ADAPTER_ATTRIBUTE_D3D11_GRAPHICS);
                    if hw == 0 {
                        ad.software.insert(key);
                    } else if graphics {
                        ad.gpus.insert(key);
                    } else {
                        ad.ml_only.insert(key);
                    }
                }
            }
        }
        if !ad.ml_only.is_empty() {
            ad.npu_device = true;
        }
        ad
    }
}

fn compute_accelerator_present() -> bool {
    unsafe {
        let Ok(set) = SetupDiGetClassDevsW(Some(&DEVCLASS_COMPUTE_ACCELERATOR), PCWSTR::null(), None, DIGCF_PRESENT)
        else {
            return false;
        };
        let mut info = SP_DEVINFO_DATA { cbSize: std::mem::size_of::<SP_DEVINFO_DATA>() as u32, ..Default::default() };
        let found = SetupDiEnumDeviceInfo(set, 0, &mut info).is_ok();
        let _ = SetupDiDestroyDeviceInfoList(set);
        found
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn classifies_adapters() {
        // Informational: shows how this machine's adapters are classified.
        println!("{:#?}", super::Adapters::discover());
    }
}
