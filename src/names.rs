//! Consistent, short sensor names: "<device>[ <n>][ <part>]", e.g. "CPU", "CPU CCD 1",
//! "GPU Hot Spot", "RAM 2", "SSD Sensor 1", "Board System", "CPU (EC)".
//!
//! Hardware-monitor apps pass through whatever each chip's driver calls a sensor
//! ("Core (Tctl/Tdie)", "cpu_f75303@4d", "Composite Temperature"). LibreHardwareMonitor's
//! sensor id says which kind of device a sensor belongs to ("/amdcpu/0/temperature/2",
//! "/nvme/1/...", "/lpc/ec/..."), which is what these rules key on.

use std::collections::{BTreeMap, HashMap};

use crate::sensors::Kind;

/// Sort order of the list.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Cat {
    Cpu,
    Gpu,
    Ram,
    Storage,
    Board,
    Other,
}

/// A sensor's name before numbering: device word, which device, and which part of it.
#[derive(Debug)]
pub struct Named {
    pub cat: Cat,
    /// "CPU", "GPU", "RAM", "SSD", "Drive", "Board", ...
    pub device: String,
    /// Identifies the physical device ("/nvme/1"), so several of the same kind get numbered.
    /// None for readings that describe a device from elsewhere (EC sensors).
    pub unit: Option<String>,
    /// "", "Hot Spot", "Core 3", "(EC)", ...
    pub part: String,
}

/// Classify one sensor. `id` is LHM's sensor id ("" when unknown), `hardware` the device
/// name, `name` the sensor's own name.
pub fn classify(id: &str, hardware: &str, name: &str, kind: Kind) -> Named {
    let unit = device_unit(id);
    let n = |cat, device: &str, part: String| Named { cat, device: device.to_string(), unit: unit.clone(), part };

    if kind == Kind::Fan {
        return fan(id, name, unit.clone());
    }
    if id.starts_with("/lpc/ec/") {
        return embedded_controller(name);
    }
    if starts_any(id, &["/amdcpu/", "/intelcpu/", "/cpu/", "/armcpu/"]) {
        return n(Cat::Cpu, "CPU", cpu_part(name));
    }
    if id.starts_with("/gpu") {
        return n(Cat::Gpu, "GPU", gpu_part(name));
    }
    if id.starts_with("/memory/dimm/") || id.starts_with("/ram/") {
        return n(Cat::Ram, "RAM", String::new());
    }
    if starts_any(id, &["/nvme/", "/ssd/"]) || (id.starts_with("/hdd/") && hardware.contains("SSD")) {
        return n(Cat::Storage, "SSD", storage_part(name));
    }
    if starts_any(id, &["/hdd/", "/ata/", "/storage/", "/scsi/"]) {
        return n(Cat::Storage, "Drive", storage_part(name));
    }
    if id.starts_with("/lpc/") || id.starts_with("/motherboard") || id.starts_with("/mainboard") {
        // Super I/O chip on the motherboard: its sensors sit around the board.
        let part = numbered(name, "Temperature", "Sensor");
        let part = if part.eq_ignore_ascii_case("system") || part.eq_ignore_ascii_case("motherboard") {
            String::new()
        } else {
            part
        };
        return Named { cat: Cat::Board, device: "Board".into(), unit: None, part };
    }
    if let Some(z) = name.strip_prefix("Zone ") {
        // Windows ACPI thermal zone: "Zone TZ00" -> "Thermal Zone 0"
        let num: String = z.chars().filter(|c| c.is_ascii_digit()).collect();
        let part = num.parse::<u32>().map(|v| v.to_string()).unwrap_or_else(|_| z.to_string());
        return Named { cat: Cat::Board, device: "Thermal Zone".into(), unit: None, part };
    }
    Named { cat: Cat::Other, device: tidy(name), unit: None, part: String::new() }
}

/// "/nvme/1/temperature/0" -> "/nvme/1"; "/memory/dimm/2/..." -> "/memory/dimm/2".
fn device_unit(id: &str) -> Option<String> {
    let segs: Vec<&str> = id.split('/').filter(|s| !s.is_empty()).collect();
    let idx = segs.iter().position(|s| s.chars().all(|c| c.is_ascii_digit()))?;
    Some(format!("/{}", segs[..=idx].join("/")))
}

fn starts_any(s: &str, prefixes: &[&str]) -> bool {
    prefixes.iter().any(|p| s.starts_with(p))
}

/// "Core #3" -> "Core 3", "Fan #1" -> "Fan 1"; trims spare spaces.
fn tidy(s: &str) -> String {
    s.replace(" #", " ").replace('#', "").split_whitespace().collect::<Vec<_>>().join(" ")
}

/// "Temperature #2" -> "Sensor 2"; anything else just tidied.
fn numbered(name: &str, word: &str, replacement: &str) -> String {
    let t = tidy(name);
    match t.strip_prefix(word) {
        Some(rest) if rest.trim().chars().all(|c| c.is_ascii_digit()) && !rest.trim().is_empty() => {
            format!("{replacement} {}", rest.trim())
        }
        Some("") => String::new(),
        _ => t,
    }
}

fn cpu_part(name: &str) -> String {
    let t = tidy(name);
    let lower = t.to_ascii_lowercase();
    // The headline CPU temperature under its various vendor names.
    if matches!(
        lower.as_str(),
        "core (tctl/tdie)" | "core (tctl)" | "core (tdie)" | "tctl/tdie" | "tctl" | "tdie" | "cpu package" | "package"
            | "cpu" | "cpu (tctl/tdie)"
    ) {
        return String::new();
    }
    let t = t.strip_prefix("CPU ").unwrap_or(&t).to_string();
    let t = t.replace(" (Tdie)", "").replace(" (Tctl)", "");
    // "CCD1" -> "CCD 1"
    if let Some(rest) = t.strip_prefix("CCD") {
        return format!("CCD {}", rest.trim());
    }
    match t.as_str() {
        "Core Max" | "Cores (Max)" => "Core Max".into(),
        "Core Average" | "Cores (Average)" => "Core Avg".into(),
        _ => t,
    }
}

fn gpu_part(name: &str) -> String {
    let t = tidy(name);
    let t = t.strip_prefix("GPU ").unwrap_or(&t).to_string();
    match t.as_str() {
        "Core" | "Temperature" | "GPU" => String::new(),
        "Memory Junction" => "Memory".into(),
        "VR SoC" => "SoC".into(),
        "VR Mem" | "VR Memory" => "Memory VR".into(),
        _ => t.trim_end_matches(" Temperature").to_string(),
    }
}

fn storage_part(name: &str) -> String {
    match tidy(name).as_str() {
        "Temperature" | "Composite Temperature" | "Composite" | "Assembly" | "Drive Temperature" => String::new(),
        t => numbered(t, "Temperature", "Sensor"),
    }
}

/// Embedded-controller sensors (laptops) are named after what they sit next to:
/// "cpu@4c", "ddr_f75303@4d", "local_f75303@4d".
fn embedded_controller(name: &str) -> Named {
    let base = name.split(['@', '_']).next().unwrap_or(name).to_ascii_lowercase();
    let (cat, device) = match base.as_str() {
        b if b.starts_with("cpu") || b.starts_with("apu") || b.starts_with("soc") => (Cat::Cpu, "CPU"),
        b if b.starts_with("gpu") || b.starts_with("dgpu") => (Cat::Gpu, "GPU"),
        b if b.starts_with("ddr") || b.starts_with("mem") || b.starts_with("dimm") || b.starts_with("ram") => {
            (Cat::Ram, "RAM")
        }
        b if b.starts_with("ssd") || b.starts_with("nvme") => (Cat::Storage, "SSD"),
        b if b.starts_with("local") || b.starts_with("board") || b.starts_with("sys") || b.starts_with("amb") => {
            (Cat::Board, "Board")
        }
        _ => (Cat::Board, "Board"),
    };
    let part = if device == "Board" && !matches!(base.as_str(), "local" | "board" | "sys" | "system" | "ambient") {
        format!("{} (EC)", tidy(&base))
    } else {
        "(EC)".to_string()
    };
    Named { cat, device: device.into(), unit: None, part }
}

fn fan(id: &str, name: &str, unit: Option<String>) -> Named {
    let t = tidy(name);
    if id.starts_with("/gpu") {
        let part = t.strip_prefix("GPU ").unwrap_or(&t).to_string();
        return Named { cat: Cat::Gpu, device: "GPU".into(), unit, part };
    }
    if starts_any(id, &["/amdcpu/", "/intelcpu/", "/cpu/"]) {
        return Named { cat: Cat::Cpu, device: "CPU".into(), unit, part: t };
    }
    // Motherboard / EC fans: "Fan 1", "CPU Fan", "System Fan 2"
    Named { cat: Cat::Board, device: t, unit: None, part: String::new() }
}

/// Guess a category from a bare label (sources without sensor ids, e.g. HWiNFO).
pub fn category_from_label(label: &str) -> Option<Cat> {
    let l = label.to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| l.contains(w));
    if has(&["gpu"]) {
        Some(Cat::Gpu)
    } else if has(&["cpu", "tctl", "tdie", "package", "core"]) {
        Some(Cat::Cpu)
    } else if has(&["dimm", "memory", "ddr", "ram"]) {
        Some(Cat::Ram)
    } else if has(&["drive", "ssd", "nvme", "disk"]) {
        Some(Cat::Storage)
    } else if has(&["motherboard", "system", "chipset", "board", "pch", "thermal zone"]) {
        Some(Cat::Board)
    } else {
        None
    }
}

/// One candidate for the compact list: category, preference rank (lower wins), value °C.
/// Rank 0: the device's headline sensor; 1: its other sensors; 2: embedded-controller readings.
pub struct Candidate {
    pub cat: Cat,
    pub rank: u8,
    pub value: f32,
}

/// Compact list: one reading each for CPU, GPU, RAM, SSD and Board, picked by best rank
/// and then the hottest (so RAM / SSD show the hottest stick / drive).
pub fn summarize(cands: &[Candidate], storage_word: &str) -> Vec<(String, f32)> {
    let mut out = Vec::new();
    for (cat, label) in [
        (Cat::Cpu, "CPU"),
        (Cat::Gpu, "GPU"),
        (Cat::Ram, "RAM"),
        (Cat::Storage, storage_word),
        (Cat::Board, "Board"),
    ] {
        let best = cands
            .iter()
            .filter(|c| c.cat == cat)
            .min_by(|a, b| a.rank.cmp(&b.rank).then(b.value.total_cmp(&a.value)));
        if let Some(c) = best {
            out.push((label.to_string(), c.value));
        }
    }
    out
}

/// Compare strings with embedded numbers naturally ("temperature/2" < "temperature/10").
pub fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    fn chunks(s: &str) -> Vec<(bool, &str)> {
        let mut out = Vec::new();
        let mut start = 0;
        let bytes = s.as_bytes();
        for i in 1..=bytes.len() {
            if i == bytes.len() || bytes[i].is_ascii_digit() != bytes[start].is_ascii_digit() {
                out.push((bytes[start].is_ascii_digit(), &s[start..i]));
                start = i;
            }
        }
        out
    }
    let (ca, cb) = (chunks(a), chunks(b));
    for (x, y) in ca.iter().zip(cb.iter()) {
        let ord = match (x, y) {
            ((true, p), (true, q)) => p.parse::<u64>().unwrap_or(0).cmp(&q.parse::<u64>().unwrap_or(0)),
            ((_, p), (_, q)) => p.cmp(q),
        };
        if ord != std::cmp::Ordering::Equal {
            return ord;
        }
    }
    ca.len().cmp(&cb.len())
}

/// Turn classified sensors into final labels: number devices when there are several of
/// one kind, then make any remaining duplicates unique with " 2", " 3".
pub fn finalize(items: &[Named]) -> Vec<String> {
    // Which physical devices exist per device word ("SSD" -> {/nvme/0, /nvme/1}).
    let mut units: HashMap<&str, BTreeMap<&str, usize>> = HashMap::new();
    for it in items {
        if let Some(u) = &it.unit {
            units.entry(&it.device).or_default().insert(u, 0);
        }
    }
    for map in units.values_mut() {
        for (i, v) in map.values_mut().enumerate() {
            *v = i + 1;
        }
    }
    let mut labels: Vec<String> = items
        .iter()
        .map(|it| {
            let mut l = it.device.clone();
            if let (Some(u), Some(map)) = (&it.unit, units.get(it.device.as_str())) {
                if map.len() > 1 {
                    l.push_str(&format!(" {}", map[u.as_str()]));
                }
            }
            if !it.part.is_empty() {
                l.push(' ');
                l.push_str(&it.part);
            }
            l
        })
        .collect();
    let mut seen: HashMap<String, usize> = HashMap::new();
    for l in labels.iter_mut() {
        let n = seen.entry(l.clone()).or_default();
        *n += 1;
        if *n > 1 {
            l.push_str(&format!(" {n}"));
        }
    }
    labels
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(rows: &[(&str, &str, &str)]) -> Vec<String> {
        let items: Vec<Named> = rows.iter().map(|(id, hw, n)| classify(id, hw, n, Kind::Temp)).collect();
        finalize(&items)
    }

    #[test]
    fn laptop_from_lhm() {
        // The Framework laptop's LHM sensors, as seen live.
        let got = names(&[
            ("/lpc/ec/temperature/0", "Embedded Controller", "local_f75303@4d"),
            ("/lpc/ec/temperature/1", "Embedded Controller", "cpu_f75303@4d"),
            ("/lpc/ec/temperature/2", "Embedded Controller", "ddr_f75303@4d"),
            ("/lpc/ec/temperature/3", "Embedded Controller", "cpu@4c"),
            ("/amdcpu/0/temperature/2", "AMD Ryzen AI 9 HX 370", "Core (Tctl/Tdie)"),
            ("/memory/dimm/1/temperature/0", "Micron", "DIMM #1"),
            ("/gpu-amd/0/temperature/4", "AMD Radeon 890M", "GPU VR SoC"),
            ("/nvme/0/temperature/0", "Sandisk", "Composite Temperature"),
            ("/nvme/0/temperature/1", "Sandisk", "Temperature #1"),
            ("/nvme/0/temperature/2", "Sandisk", "Temperature #2"),
        ]);
        assert_eq!(
            got,
            [
                "Board (EC)", "CPU (EC)", "RAM (EC)", "CPU (EC) 2", "CPU", "RAM", "GPU SoC", "SSD", "SSD Sensor 1",
                "SSD Sensor 2"
            ]
        );
    }

    #[test]
    fn desktop_from_lhm() {
        let got = names(&[
            ("/amdcpu/0/temperature/2", "AMD Ryzen 9 7950X", "Core (Tctl/Tdie)"),
            ("/amdcpu/0/temperature/3", "AMD Ryzen 9 7950X", "CCD1 (Tdie)"),
            ("/amdcpu/0/temperature/6", "AMD Ryzen 9 7950X", "CPU Core #3"),
            ("/gpu-nvidia/0/temperature/0", "RTX 4070", "GPU Core"),
            ("/gpu-nvidia/0/temperature/2", "RTX 4070", "GPU Hot Spot"),
            ("/gpu-nvidia/0/temperature/3", "RTX 4070", "GPU Memory Junction"),
            ("/nvme/0/temperature/0", "Samsung 990", "Composite Temperature"),
            ("/nvme/1/temperature/0", "WD SN850", "Composite Temperature"),
            ("/memory/dimm/0/temperature/0", "Kingston", "DIMM #0"),
            ("/memory/dimm/2/temperature/0", "Kingston", "DIMM #2"),
            ("/lpc/nct6798d/0/temperature/0", "Nuvoton NCT6798D", "System"),
            ("/lpc/nct6798d/0/temperature/1", "Nuvoton NCT6798D", "CPU Core"),
            ("/lpc/nct6798d/0/temperature/5", "Nuvoton NCT6798D", "Temperature #3"),
        ]);
        assert_eq!(
            got,
            [
                "CPU", "CPU CCD 1", "CPU Core 3", "GPU", "GPU Hot Spot", "GPU Memory", "SSD 1", "SSD 2", "RAM 1",
                "RAM 2", "Board", "Board CPU Core", "Board Sensor 3"
            ]
        );
    }

    #[test]
    fn compact_list() {
        let c = |cat, rank, value| Candidate { cat, rank, value };
        // Laptop: CPU headline beats EC; GPU only has a secondary sensor; board only via EC.
        let got = summarize(
            &[
                c(Cat::Cpu, 2, 44.0),
                c(Cat::Cpu, 0, 50.0),
                c(Cat::Gpu, 1, 49.0),
                c(Cat::Ram, 0, 44.0),
                c(Cat::Ram, 2, 37.0),
                c(Cat::Storage, 0, 36.0),
                c(Cat::Storage, 1, 40.0),
                c(Cat::Board, 2, 41.0),
            ],
            "SSD",
        );
        assert_eq!(
            got,
            [("CPU".into(), 50.0), ("GPU".into(), 49.0), ("RAM".into(), 44.0), ("SSD".into(), 36.0), ("Board".into(), 41.0)]
        );
        // Two drives: the hotter headline wins.
        let got = summarize(&[c(Cat::Storage, 0, 38.0), c(Cat::Storage, 0, 45.0)], "SSD");
        assert_eq!(got, [("SSD".to_string(), 45.0)]);
        assert_eq!(category_from_label("CPU (Tctl/Tdie)"), Some(Cat::Cpu));
        assert_eq!(category_from_label("GPU Temperature"), Some(Cat::Gpu));
        assert_eq!(category_from_label("Drive Temperature"), Some(Cat::Storage));
    }

    #[test]
    fn numbers_several_devices() {
        let got = names(&[
            ("/intelcpu/0/temperature/0", "Xeon", "CPU Package"),
            ("/intelcpu/1/temperature/0", "Xeon", "CPU Package"),
            ("/gpu-nvidia/0/temperature/0", "RTX", "GPU Core"),
            ("/gpu-amd/0/temperature/0", "Radeon", "GPU Core"),
        ]);
        assert_eq!(got, ["CPU 1", "CPU 2", "GPU 2", "GPU 1"]); // units ordered by id: /gpu-amd < /gpu-nvidia
    }

    #[test]
    fn zones_and_fans() {
        assert_eq!(names(&[("", "", "Zone TZ00"), ("", "", "Zone TZ03")]), ["Thermal Zone 0", "Thermal Zone 3"]);
        let fans: Vec<Named> = [
            ("/lpc/ec/fan/0", "Fan 1"),
            ("/lpc/nct6798d/0/fan/1", "Fan #2"),
            ("/gpu-nvidia/0/fan/1", "GPU Fan 1"),
        ]
        .iter()
        .map(|(id, n)| classify(id, "", n, Kind::Fan))
        .collect();
        assert_eq!(finalize(&fans), ["Fan 1", "Fan 2", "GPU Fan 1"]);
    }
}
