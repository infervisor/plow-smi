//! Pure parsers for macOS GPU driver data.
//!
//! The platform layer (`ffi::macos`) turns CoreFoundation values from the IOKit
//! registry into [`Plist`]; everything here is plain Rust, so it is unit
//! tested on every host with fixtures captured from real Macs.
//!
//! Sources, all published by the GPU driver itself and readable without root:
//! - `IOAccelerator` service properties: `PerformanceStatistics`, model, core count.
//! - The accelerator's PCI parent (Intel Macs): vendor id, model, bus location.
//! - One user-client child per process with a GPU context: `IOUserClientCreator`
//!   (`"pid N, name"`) and `AppUsage` (accumulated GPU time per command queue).
//! - SMC keys for fans and temperatures.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use std::collections::{BTreeMap, HashMap};

use crate::{GpuProcessInfo, Vendor};

/// A property-list value, converted from a CoreFoundation object.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Plist {
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Data(Vec<u8>),
    Array(Vec<Plist>),
    Dict(BTreeMap<String, Plist>),
}

impl Plist {
    pub(crate) fn get(&self, key: &str) -> Option<&Plist> {
        match self {
            Plist::Dict(map) => map.get(key),
            _ => None,
        }
    }

    pub(crate) fn as_f64(&self) -> Option<f64> {
        match self {
            Plist::Int(v) => Some(*v as f64),
            Plist::Float(v) if v.is_finite() => Some(*v),
            _ => None,
        }
    }

    pub(crate) fn as_u64(&self) -> Option<u64> {
        match self {
            Plist::Int(v) => u64::try_from(*v).ok(),
            Plist::Float(v) if v.is_finite() && *v >= 0.0 && *v <= u64::MAX as f64 => {
                Some(*v as u64)
            }
            _ => None,
        }
    }

    /// A string, or NUL-terminated UTF-8 bytes (how PCI nodes store `model`).
    pub(crate) fn as_text(&self) -> Option<String> {
        let text = match self {
            Plist::Str(s) => s.clone(),
            Plist::Data(bytes) => {
                let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
                std::str::from_utf8(&bytes[..end]).ok()?.to_string()
            }
            _ => return None,
        };
        let text = text.trim();
        (!text.is_empty()).then(|| text.to_string())
    }

    /// A little-endian integer stored as data (PCI `vendor-id`), or a number.
    pub(crate) fn as_le_u32(&self) -> Option<u32> {
        match self {
            Plist::Data(bytes) if (1..=4).contains(&bytes.len()) => {
                let mut buf = [0u8; 4];
                buf[..bytes.len()].copy_from_slice(bytes);
                Some(u32::from_le_bytes(buf))
            }
            other => other.as_u64().and_then(|v| u32::try_from(v).ok()),
        }
    }
}

/// What the driver's `PerformanceStatistics` dictionary reports.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct DriverStats {
    pub device_utilization: Option<f32>,
    pub renderer_utilization: Option<f32>,
    pub tiler_utilization: Option<f32>,
    pub in_use_system_memory: Option<u64>,
    pub allocated_system_memory: Option<u64>,
    pub vram_used: Option<u64>,
    pub vram_free: Option<u64>,
    pub temperature: Option<f32>,
    pub fan_percent: Option<f32>,
    pub power_watts: Option<f32>,
    pub core_clock_mhz: Option<u32>,
    pub memory_clock_mhz: Option<u32>,
    pub recoveries: Option<u64>,
}

fn first<'a>(stats: &'a Plist, keys: &[&str]) -> Option<&'a Plist> {
    keys.iter().find_map(|k| stats.get(k))
}

fn percent(stats: &Plist, keys: &[&str]) -> Option<f32> {
    let v = first(stats, keys)?.as_f64()?;
    (0.0..=100.0).contains(&v).then_some(v as f32)
}

fn bytes(stats: &Plist, keys: &[&str]) -> Option<u64> {
    first(stats, keys)?.as_u64()
}

fn mhz(stats: &Plist, keys: &[&str]) -> Option<u32> {
    let v = first(stats, keys)?.as_f64()?;
    (v > 0.0 && v < 100_000.0).then_some(v.round() as u32)
}

/// Parse `PerformanceStatistics`. Key names differ per driver (Apple AGX, AMD,
/// Intel); unknown keys are ignored and out-of-range values dropped.
pub(crate) fn parse_performance_statistics(stats: &Plist) -> DriverStats {
    DriverStats {
        device_utilization: percent(stats, &["Device Utilization %", "GPU Activity(%)"]),
        renderer_utilization: percent(stats, &["Renderer Utilization %"]),
        tiler_utilization: percent(stats, &["Tiler Utilization %"]),
        in_use_system_memory: bytes(stats, &["In use system memory"]),
        allocated_system_memory: bytes(stats, &["Alloc system memory"]),
        vram_used: bytes(stats, &["vramUsedBytes"]),
        vram_free: bytes(stats, &["vramFreeBytes"]),
        temperature: first(stats, &["Temperature(C)"])
            .and_then(Plist::as_f64)
            .filter(|t| *t > 0.0 && *t <= 150.0)
            .map(|t| t as f32),
        fan_percent: percent(stats, &["Fan Speed(%)"]),
        power_watts: first(stats, &["Total Power(W)"])
            .and_then(Plist::as_f64)
            .filter(|w| *w >= 0.0 && *w < 10_000.0)
            .map(|w| w as f32),
        core_clock_mhz: mhz(stats, &["Core Clock(MHz)"]),
        memory_clock_mhz: mhz(stats, &["Memory Clock(MHz)"]),
        recoveries: bytes(stats, &["recoveryCount"]),
    }
}

/// Static facts about one accelerator.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct AcceleratorInfo {
    pub vendor: Option<Vendor>,
    pub model: Option<String>,
    /// `0000:bb:dd.f`, when the PCI parent reports its location.
    pub pci_bus_id: Option<String>,
    pub core_count: Option<u32>,
}

/// Map a PCI vendor id to a vendor.
pub(crate) fn pci_vendor(id: u32) -> Option<Vendor> {
    match id & 0xffff {
        0x1002 | 0x1022 => Some(Vendor::Amd),
        0x8086 => Some(Vendor::Intel),
        0x10de => Some(Vendor::Nvidia),
        0x106b => Some(Vendor::Apple),
        _ => None,
    }
}

/// `pcidebug` is `"bus:device:function"`, optionally followed by `(..)`.
pub(crate) fn pci_bus_id(pcidebug: &str) -> Option<String> {
    let head = pcidebug.split('(').next()?.trim();
    let parts: Vec<u32> = head
        .split(':')
        .map(|p| p.trim().parse().ok())
        .collect::<Option<_>>()?;
    match parts[..] {
        [bus, dev, func] if bus < 256 && dev < 32 && func < 8 => {
            Some(format!("0000:{bus:02x}:{dev:02x}.{func:x}"))
        }
        _ => None,
    }
}

/// Describe an accelerator from its own properties and its PCI parent's.
pub(crate) fn parse_accelerator(
    class: &str,
    props: &Plist,
    pci: Option<&Plist>,
) -> AcceleratorInfo {
    let from_class = if class.starts_with("AGX") {
        Some(Vendor::Apple)
    } else if class.starts_with("AMD") || class.starts_with("ATI") {
        Some(Vendor::Amd)
    } else if class.starts_with("Intel") {
        Some(Vendor::Intel)
    } else if class.starts_with("NV") || class.starts_with("GeForce") {
        Some(Vendor::Nvidia)
    } else {
        None
    };
    let vendor = pci
        .and_then(|p| p.get("vendor-id"))
        .and_then(Plist::as_le_u32)
        .and_then(pci_vendor)
        .or(from_class);
    let model = props
        .get("model")
        .and_then(Plist::as_text)
        .or_else(|| pci.and_then(|p| p.get("model")).and_then(Plist::as_text));
    AcceleratorInfo {
        vendor,
        model,
        pci_bus_id: pci
            .and_then(|p| p.get("pcidebug"))
            .and_then(Plist::as_text)
            .and_then(|s| pci_bus_id(&s)),
        core_count: props
            .get("gpu-core-count")
            .and_then(Plist::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .filter(|v| *v > 0),
    }
}

/// One process's GPU context as the driver records it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ClientUsage {
    pub pid: u32,
    pub name: String,
    /// Accumulated GPU time over every command queue, in nanoseconds.
    pub gpu_time_ns: u64,
    /// Graphics/compute APIs the queues use (`Metal`, `OpenGL`, `OpenCL`...).
    pub apis: Vec<String>,
}

/// `"pid 123, WindowServer"` → `(123, "WindowServer")`.
pub(crate) fn parse_creator(creator: &str) -> Option<(u32, String)> {
    let rest = creator.trim().strip_prefix("pid ")?;
    let (pid, name) = match rest.split_once(',') {
        Some((pid, name)) => (pid, name.trim()),
        None => (rest, ""),
    };
    Some((pid.trim().parse().ok()?, name.to_string()))
}

/// Parse one accelerator user client. Clients without a creator (kernel or
/// driver-internal) are skipped.
pub(crate) fn parse_user_client(props: &Plist) -> Option<ClientUsage> {
    let (pid, name) = parse_creator(&props.get("IOUserClientCreator")?.as_text()?)?;
    let mut gpu_time_ns = 0u64;
    let mut apis = Vec::new();
    if let Some(Plist::Array(queues)) = props.get("AppUsage") {
        for queue in queues {
            if let Some(t) = queue.get("accumulatedGPUTime").and_then(Plist::as_u64) {
                gpu_time_ns = gpu_time_ns.saturating_add(t);
            }
            if let Some(api) = queue.get("API").and_then(Plist::as_text) {
                if !apis.contains(&api) {
                    apis.push(api);
                }
            }
        }
    }
    Some(ClientUsage {
        pid,
        name,
        gpu_time_ns,
        apis,
    })
}

/// `C`, `G` or `C+G`, from the APIs a process uses. Metal serves both.
pub(crate) fn process_type(apis: &[String]) -> &'static str {
    let (mut compute, mut graphics) = (false, false);
    for api in apis {
        let api = api.to_ascii_lowercase();
        if api.contains("opencl") || api.contains("coreml") || api.contains("mps") {
            compute = true;
        } else if api.contains("metal") {
            compute = true;
            graphics = true;
        } else {
            graphics = true;
        }
    }
    match (compute, graphics) {
        (true, true) => "C+G",
        (true, false) => "C",
        _ => "G",
    }
}

/// Turns accumulated GPU time into per-process GPU share between samples.
#[derive(Debug, Default)]
pub(crate) struct ProcessTracker {
    previous: HashMap<(u32, u32), u64>,
}

impl ProcessTracker {
    /// Processes on `device` now. `elapsed` is the wall time since the last
    /// call for this device; a process seen for the first time, or whose GPU
    /// time went backwards (a queue closed), has no share this round.
    pub(crate) fn update(
        &mut self,
        device: u32,
        clients: &[ClientUsage],
        elapsed: Option<f64>,
    ) -> Vec<GpuProcessInfo> {
        let mut by_pid: BTreeMap<u32, (u64, Vec<String>)> = BTreeMap::new();
        for c in clients {
            let entry = by_pid.entry(c.pid).or_default();
            entry.0 = entry.0.saturating_add(c.gpu_time_ns);
            for api in &c.apis {
                if !entry.1.contains(api) {
                    entry.1.push(api.clone());
                }
            }
        }
        self.previous
            .retain(|(d, pid), _| *d != device || by_pid.contains_key(pid));
        by_pid
            .into_iter()
            .map(|(pid, (time, apis))| {
                let before = self.previous.insert((device, pid), time);
                let share = match (before, elapsed) {
                    (Some(before), Some(secs)) if time >= before && secs > 0.0 => Some(
                        ((time - before) as f64 / (secs * 1e9) * 100.0).clamp(0.0, 100.0) as f32,
                    ),
                    _ => None,
                };
                GpuProcessInfo {
                    pid,
                    gpu_index: device,
                    gpu_memory_bytes: None,
                    gpu_utilization: share,
                    process_type: process_type(&apis).to_string(),
                }
            })
            .collect()
    }
}

/// Decode an SMC value by its four-character type. `None` for types that are
/// not numbers.
pub(crate) fn smc_value(kind: &[u8; 4], bytes: &[u8]) -> Option<f32> {
    let be16 = || Some(u16::from_be_bytes(bytes.get(..2)?.try_into().ok()?));
    let value = match kind {
        b"flt " => f32::from_le_bytes(bytes.get(..4)?.try_into().ok()?),
        b"sp78" => be16()? as i16 as f32 / 256.0,
        b"fpe2" => be16()? as f32 / 4.0,
        b"ui8 " => *bytes.first()? as f32,
        b"ui16" => be16()? as f32,
        b"ui32" => u32::from_be_bytes(bytes.get(..4)?.try_into().ok()?) as f32,
        _ => return None,
    };
    value.is_finite().then_some(value)
}

/// Which SMC temperature keys a platform exposes, and what they measure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SensorRole {
    Cpu,
    Gpu,
    Other,
}

/// Classify an SMC temperature key. Apple Silicon uses `Tp`/`Te` (CPU
/// clusters), `Tg` (GPU) and `Ts`; Intel Macs `TC` (CPU) and `TG` (GPU).
pub(crate) fn sensor_role(key: &str) -> Option<SensorRole> {
    let prefix = key.get(..2)?;
    match prefix {
        "Tp" | "Te" | "TC" => Some(SensorRole::Cpu),
        "Tg" | "TG" => Some(SensorRole::Gpu),
        "Ts" => Some(SensorRole::Other),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dict(entries: &[(&str, Plist)]) -> Plist {
        Plist::Dict(
            entries
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        )
    }

    /// `PerformanceStatistics` as an M-series Mac reports it (values trimmed).
    fn apple_stats() -> Plist {
        dict(&[
            ("Device Utilization %", Plist::Int(37)),
            ("Renderer Utilization %", Plist::Int(35)),
            ("Tiler Utilization %", Plist::Int(12)),
            ("In use system memory", Plist::Int(1_610_612_736)),
            ("Alloc system memory", Plist::Int(4_294_967_296)),
            ("recoveryCount", Plist::Int(0)),
            ("SplitSceneCount", Plist::Int(0)),
        ])
    }

    /// An AMD Radeon on an Intel Mac.
    fn amd_stats() -> Plist {
        dict(&[
            ("GPU Activity(%)", Plist::Int(62)),
            ("vramUsedBytes", Plist::Int(2_147_483_648)),
            ("vramFreeBytes", Plist::Int(6_442_450_944)),
            ("Temperature(C)", Plist::Int(58)),
            ("Fan Speed(%)", Plist::Int(41)),
            ("Total Power(W)", Plist::Float(31.5)),
            ("Core Clock(MHz)", Plist::Int(1300)),
            ("Memory Clock(MHz)", Plist::Int(1500)),
        ])
    }

    #[test]
    fn apple_driver_statistics() {
        let s = parse_performance_statistics(&apple_stats());
        assert_eq!(s.device_utilization, Some(37.0));
        assert_eq!(s.renderer_utilization, Some(35.0));
        assert_eq!(s.tiler_utilization, Some(12.0));
        assert_eq!(s.in_use_system_memory, Some(1_610_612_736));
        assert_eq!(s.allocated_system_memory, Some(4_294_967_296));
        assert_eq!(s.recoveries, Some(0));
        assert_eq!(
            (s.vram_used, s.temperature, s.fan_percent),
            (None, None, None)
        );
    }

    #[test]
    fn amd_driver_statistics() {
        let s = parse_performance_statistics(&amd_stats());
        assert_eq!(s.device_utilization, Some(62.0));
        assert_eq!((s.vram_used, s.vram_free), (Some(2 << 30), Some(6 << 30)));
        assert_eq!(s.temperature, Some(58.0));
        assert_eq!(s.fan_percent, Some(41.0));
        assert_eq!(s.power_watts, Some(31.5));
        assert_eq!(
            (s.core_clock_mhz, s.memory_clock_mhz),
            (Some(1300), Some(1500))
        );
    }

    #[test]
    fn out_of_range_values_are_dropped_not_clamped() {
        let s = parse_performance_statistics(&dict(&[
            ("Device Utilization %", Plist::Int(140)),
            ("Temperature(C)", Plist::Int(0)),
            ("vramUsedBytes", Plist::Int(-1)),
            ("Fan Speed(%)", Plist::Float(f64::NAN)),
        ]));
        assert_eq!(s, DriverStats::default());
        assert_eq!(
            parse_performance_statistics(&Plist::Int(3)),
            DriverStats::default()
        );
    }

    #[test]
    fn accelerator_identity_from_class_and_pci_parent() {
        let apple = parse_accelerator(
            "AGXAcceleratorG16X",
            &dict(&[
                ("model", Plist::Str("Apple M4 Pro".into())),
                ("gpu-core-count", Plist::Int(20)),
            ]),
            None,
        );
        assert_eq!(apple.vendor, Some(Vendor::Apple));
        assert_eq!(apple.model.as_deref(), Some("Apple M4 Pro"));
        assert_eq!(apple.core_count, Some(20));
        assert_eq!(apple.pci_bus_id, None);

        let pci = dict(&[
            ("vendor-id", Plist::Data(vec![0x02, 0x10, 0, 0])),
            ("model", Plist::Data(b"AMD Radeon Pro 5500M\0".to_vec())),
            ("pcidebug", Plist::Str("1:0:0(0:0)".into())),
        ]);
        let amd = parse_accelerator(
            "AMDRadeonX6000_AMDNavi14GraphicsAccelerator",
            &dict(&[]),
            Some(&pci),
        );
        assert_eq!(amd.vendor, Some(Vendor::Amd));
        assert_eq!(amd.model.as_deref(), Some("AMD Radeon Pro 5500M"));
        assert_eq!(amd.pci_bus_id.as_deref(), Some("0000:01:00.0"));

        let intel = parse_accelerator(
            "IntelAccelerator",
            &dict(&[]),
            Some(&dict(&[("vendor-id", Plist::Data(vec![0x86, 0x80, 0, 0]))])),
        );
        assert_eq!(intel.vendor, Some(Vendor::Intel));
        assert_eq!(parse_accelerator("Unknown", &dict(&[]), None).vendor, None);
    }

    #[test]
    fn pci_locations() {
        assert_eq!(pci_bus_id("0:2:0").as_deref(), Some("0000:00:02.0"));
        assert_eq!(pci_bus_id("193:0:1(3:7)").as_deref(), Some("0000:c1:00.1"));
        assert_eq!(pci_bus_id("1:40:0"), None);
        assert_eq!(pci_bus_id("garbage"), None);
    }

    fn client(pid: i64, name: &str, queues: &[(&str, i64)]) -> Plist {
        dict(&[
            (
                "IOUserClientCreator",
                Plist::Str(format!("pid {pid}, {name}")),
            ),
            (
                "AppUsage",
                Plist::Array(
                    queues
                        .iter()
                        .map(|(api, t)| {
                            dict(&[
                                ("API", Plist::Str(api.to_string())),
                                ("accumulatedGPUTime", Plist::Int(*t)),
                            ])
                        })
                        .collect(),
                ),
            ),
        ])
    }

    #[test]
    fn user_clients() {
        let c = parse_user_client(&client(321, "WindowServer", &[("Metal", 10), ("Metal", 5)]))
            .unwrap();
        assert_eq!(
            (c.pid, c.name.as_str(), c.gpu_time_ns),
            (321, "WindowServer", 15)
        );
        assert_eq!(c.apis, vec!["Metal".to_string()]);
        assert_eq!(parse_creator("pid 7"), Some((7, String::new())));
        assert_eq!(parse_creator("kernel"), None);
        assert!(parse_user_client(&dict(&[])).is_none());
        let bare = parse_user_client(&dict(&[(
            "IOUserClientCreator",
            Plist::Str("pid 9, x".into()),
        )]))
        .unwrap();
        assert_eq!(bare.gpu_time_ns, 0);
    }

    #[test]
    fn process_types() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(process_type(&s(&["Metal"])), "C+G");
        assert_eq!(process_type(&s(&["OpenCL"])), "C");
        assert_eq!(process_type(&s(&["OpenGL"])), "G");
        assert_eq!(process_type(&[]), "G");
    }

    #[test]
    fn tracker_gives_share_of_wall_time_and_forgets_exited_processes() {
        let mut t = ProcessTracker::default();
        let usage = |pid, ns| ClientUsage {
            pid,
            name: String::new(),
            gpu_time_ns: ns,
            apis: vec!["Metal".into()],
        };
        let first = t.update(
            0,
            &[usage(1, 1_000_000_000), usage(1, 0), usage(2, 0)],
            None,
        );
        assert_eq!(first.len(), 2);
        assert!(first
            .iter()
            .all(|p| p.gpu_utilization.is_none() && p.gpu_memory_bytes.is_none()));
        // 250 ms of GPU time in a 1 s window.
        let second = t.update(0, &[usage(1, 1_250_000_000), usage(2, 0)], Some(1.0));
        assert_eq!(second[0].gpu_utilization, Some(25.0));
        assert_eq!(second[1].gpu_utilization, Some(0.0));
        // A closed queue makes the total go backwards: no share, not negative.
        let third = t.update(0, &[usage(1, 100)], Some(1.0));
        assert_eq!(third.len(), 1);
        assert_eq!(third[0].gpu_utilization, None);
        // Pid 2 exited and is forgotten: if the pid returns it starts fresh.
        let fourth = t.update(0, &[usage(1, 100), usage(2, 5)], Some(1.0));
        assert_eq!(fourth[1].gpu_utilization, None);
        // Devices are tracked separately.
        assert_eq!(
            t.update(1, &[usage(1, 0)], Some(1.0))[0].gpu_utilization,
            None
        );
    }

    #[test]
    fn smc_values() {
        assert_eq!(smc_value(b"flt ", &42.5f32.to_le_bytes()), Some(42.5));
        assert_eq!(smc_value(b"sp78", &[0x2d, 0x80]), Some(45.5));
        assert_eq!(smc_value(b"sp78", &[0xff, 0x00]), Some(-1.0));
        assert_eq!(smc_value(b"fpe2", &[0x1f, 0x40]), Some(2000.0));
        assert_eq!(smc_value(b"ui8 ", &[2]), Some(2.0));
        assert_eq!(smc_value(b"ui16", &[0x01, 0x00]), Some(256.0));
        assert_eq!(smc_value(b"ui32", &[0, 0, 1, 0]), Some(256.0));
        assert_eq!(smc_value(b"ch8*", &[1, 2]), None);
        assert_eq!(smc_value(b"flt ", &[1]), None);
        assert_eq!(smc_value(b"flt ", &f32::NAN.to_le_bytes()), None);
    }

    #[test]
    fn sensor_roles() {
        assert_eq!(sensor_role("Tp09"), Some(SensorRole::Cpu));
        assert_eq!(sensor_role("TC0P"), Some(SensorRole::Cpu));
        assert_eq!(sensor_role("Tg0f"), Some(SensorRole::Gpu));
        assert_eq!(sensor_role("TG0D"), Some(SensorRole::Gpu));
        assert_eq!(sensor_role("Ts0P"), Some(SensorRole::Other));
        assert_eq!(sensor_role("TB0T"), None);
        assert_eq!(sensor_role("T"), None);
    }
}
