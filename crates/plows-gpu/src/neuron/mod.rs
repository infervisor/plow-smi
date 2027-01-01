//! AWS Neuron devices (Trainium, Inferentia) from the driver's sysfs and
//! `/proc`: no library, no FFI, no device open.
//!
//! The `neuron` kernel driver publishes one directory per device under
//! `/sys/devices/virtual/neuron_device/neuronN/`, with one `neuron_coreM/`
//! per NeuronCore inside it. The driver sums the runtime's per-process
//! counters (the Neuron data store) into those files, so a reader sees what
//! `neuron-monitor` sees for the whole device without opening `/dev/neuronN`:
//!
//! - **Identity**: `info/architecture/{device_name,arch_type,instance_type}`,
//!   `info/serial_number`, `info/fw_build`, `info/connected_devices`.
//! - **Busy time**: `neuron_coreM/stats/.../other_info/nc_time_in_use/total`,
//!   time the core spent executing, accumulated while the device is open.
//!   Utilization is its rate over a sample window. The driver states no unit;
//!   on a Trainium2 host under steady load it advanced by 0.66–0.77 × 10¹² per
//!   core over 10 s, which only picoseconds make sense of (66–77 % busy).
//! - **Device memory**: `neuron_coreM/stats/memory_usage/device_mem/total`,
//!   bytes currently allocated on the core's HBM.
//! - **Temperature**: `stats/hardware/temperature`, one line per die (°C).
//! - **Power**: `stats/hardware/power/utilization`, a record of the driver's
//!   last window (`POWER_STATUS_VALID`, epoch timestamp, then min, max and
//!   average) as a percentage of the board's maximum, refreshed about once a
//!   minute.
//!
//! The layout moves between driver releases (driver 2.32 nests core counters
//! under `stats/application/`; the public guide shows them directly under
//! `stats/`, and puts power at `stats/power/`), so every path is looked up from a
//! list of candidates. The devices are virtual: sysfs does not link them to
//! their PCI functions.
//!
//! Reading is all this module does. Several files are writable (a write clears
//! a counter; `ctrl/reset` resets the device) and `/dev/neuronN` may be
//! writable by everyone, so nothing here opens a file for writing or touches a
//! device node: a test checks this module's source for it.
//!
//! Every path is resolved under the host root ([`crate::amdgpu::HOST_ROOT_ENV`]).

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::amdgpu::read_trim;
use crate::error::{GpuError, Result};
use crate::metrics::EccErrors;

/// Where the driver publishes its devices, relative to the host root.
pub const SYSFS_DIR: &str = "sys/devices/virtual/neuron_device";

/// The driver's version, relative to the host root.
const MODULE_VERSION: &str = "sys/module/neuron/version";

const GIB: u64 = 1 << 30;

/// Candidate paths (relative to a core directory) of a core's accumulated
/// busy time (picoseconds), newest layout first.
const TIME_IN_USE: &[&str] = &[
    "stats/application/other_info/nc_time_in_use/total",
    "stats/other_info/nc_time_in_use/total",
];

/// Candidate paths of a core's current device-memory use.
const DEVICE_MEM: &[&str] = &["stats/memory_usage/device_mem/total"];

/// Candidate paths (relative to a device directory) of the power record.
const POWER: &[&str] = &[
    "stats/hardware/power/utilization",
    "stats/power/utilization",
];

/// Candidate paths of the per-die temperature.
const TEMPERATURE: &[&str] = &["stats/hardware/temperature"];

/// ECC counter files (relative to a device directory) with the memory and the
/// kind of error each counts. Older drivers publish only some of them.
const ECC: &[(&str, &str, &str)] = &[
    ("stats/hardware/mem_ecc_corrected", "device", "corrected"),
    (
        "stats/hardware/mem_ecc_uncorrected",
        "device",
        "uncorrected",
    ),
    (
        "stats/hardware/mem_ecc_repairable_uncorrected",
        "device",
        "repairable_uncorrected",
    ),
    ("stats/hardware/sram_ecc_corrected", "sram", "corrected"),
    ("stats/hardware/sram_ecc_uncorrected", "sram", "uncorrected"),
];

/// One Neuron device (one `neuronN` directory).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    /// The driver's device index, the `N` in `neuronN` and `/dev/neuronN`.
    pub index: u32,
    /// `neuronN` directory under the host root.
    pub dir: PathBuf,
    /// NeuronCore ids present on the device (`neuron_coreM`), ascending.
    pub cores: Vec<u32>,
    /// Product name from the driver (`info/architecture/device_name`).
    pub device_name: Option<String>,
    /// Architecture from the driver (`info/architecture/arch_type`).
    pub arch_type: Option<String>,
    /// EC2 instance family from the driver (`info/architecture/instance_type`).
    pub instance_type: Option<String>,
    /// Board serial number.
    pub serial: Option<String>,
    /// Firmware build.
    pub fw_build: Option<String>,
    /// Indices of devices linked to this one.
    pub connected: Vec<u32>,
    /// PCI address, when sysfs links the device to its PCI function.
    pub pci_addr: Option<String>,
}

impl Device {
    /// Device node a workload opens to use this device. Compared with
    /// `/proc/<pid>/fd` link targets only; never opened.
    pub fn dev_node(&self) -> String {
        format!("/dev/neuron{}", self.index)
    }

    /// Product name for display.
    pub fn model(&self) -> String {
        match self.device_name.as_deref().map(str::trim) {
            Some(name) if !name.is_empty() => {
                if name.to_ascii_lowercase().starts_with("aws") {
                    name.to_string()
                } else {
                    format!("AWS {name}")
                }
            }
            _ => "AWS Neuron device".into(),
        }
    }

    /// HBM per device from the published specifications, by product name.
    /// The driver does not publish it in sysfs.
    pub fn hbm_bytes(&self) -> Option<u64> {
        let name = self.device_name.as_deref()?.trim().to_ascii_lowercase();
        let name = name.strip_prefix("aws ").unwrap_or(&name);
        Some(match name {
            "trainium2" => 96 * GIB,
            "trainium" | "trainium1" | "inferentia2" => 32 * GIB,
            _ => return None,
        })
    }
}

/// Whether the driver publishes any device on this host right now.
pub fn present() -> bool {
    discover(&crate::amdgpu::host_root()).is_ok()
}

/// Every Neuron device the driver publishes, ordered by index.
pub fn discover(root: &Path) -> Result<Vec<Device>> {
    let dir = root.join(SYSFS_DIR);
    let entries = fs::read_dir(&dir).map_err(|e| {
        GpuError::NoDevices(format!("no Neuron driver sysfs ({}: {e})", dir.display()))
    })?;
    let mut devices: Vec<Device> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let index = name.strip_prefix("neuron")?.parse().ok()?;
            Some(probe(&e.path(), index))
        })
        .collect();
    if devices.is_empty() {
        return Err(GpuError::NoDevices("no Neuron device in sysfs".into()));
    }
    devices.sort_by_key(|d| d.index);
    Ok(devices)
}

fn probe(dir: &Path, index: u32) -> Device {
    let mut cores: Vec<u32> = fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(|e| e.ok()?.file_name().into_string().ok())
                .filter_map(|n| n.strip_prefix("neuron_core")?.parse().ok())
                .collect()
        })
        .unwrap_or_default();
    cores.sort_unstable();
    let info = dir.join("info");
    let arch = info.join("architecture");
    Device {
        index,
        dir: dir.to_path_buf(),
        cores,
        device_name: non_empty(&arch.join("device_name")),
        arch_type: non_empty(&arch.join("arch_type")),
        instance_type: non_empty(&arch.join("instance_type")),
        serial: non_empty(&info.join("serial_number")),
        fw_build: non_empty(&info.join("fw_build")),
        connected: read_trim(&info.join("connected_devices"))
            .or_else(|| read_trim(&dir.join("connected_devices")))
            .map(|s| parse_ids(&s))
            .unwrap_or_default(),
        pci_addr: fs::read_link(dir.join("device"))
            .ok()
            .and_then(|t| t.file_name()?.to_str().map(str::to_string))
            .filter(|n| n.contains(':')),
    }
}

/// The driver's version (`2.32.27.0`), when the module publishes it.
pub fn driver_version(root: &Path) -> Option<String> {
    non_empty(&root.join(MODULE_VERSION))
}

/// Whether this driver adds a running process's busy time to sysfs as it
/// accumulates. Before 2.30 it did so only when the process closed the device:
/// the counter stands still under full load, then jumps (measured on Trainium2
/// with drivers 2.25 to 2.32; a newer runtime does not help an old driver). An
/// unreadable version counts as current.
pub fn busy_time_is_live(driver_version: Option<&str>) -> bool {
    let mut parts = driver_version.unwrap_or_default().split('.');
    let mut next = || parts.next()?.parse::<u32>().ok();
    match (next(), next()) {
        (Some(major), Some(minor)) => (major, minor) >= (2, 30),
        _ => true,
    }
}

/// The driver's version on this host (under the host root).
pub fn host_driver_version() -> Option<String> {
    driver_version(&crate::amdgpu::host_root())
}

/// One reading of a device's live values.
#[derive(Debug, Clone, PartialEq)]
pub struct Reading {
    /// When it was taken.
    pub at: Instant,
    /// Accumulated busy time per core, in `Device::cores` order (ps).
    pub time_in_use_ps: Vec<Option<u64>>,
    /// Device memory in use per core, in `Device::cores` order (bytes).
    pub device_mem: Vec<Option<u64>>,
    /// Hottest die, as the driver reports it.
    pub temperature: Option<f32>,
    /// Average power over the driver's last window, as a percentage of the
    /// board's maximum.
    pub power_percent: Option<f32>,
    /// Memory error counts, for the counters this driver publishes.
    pub ecc_errors: Vec<EccErrors>,
}

/// Read a device's live values: a few small sysfs reads per core.
pub fn read(device: &Device) -> Reading {
    let core_dirs: Vec<PathBuf> = device
        .cores
        .iter()
        .map(|c| device.dir.join(format!("neuron_core{c}")))
        .collect();
    Reading {
        at: Instant::now(),
        time_in_use_ps: core_dirs
            .iter()
            .map(|d| first_u64(d, TIME_IN_USE))
            .collect(),
        device_mem: core_dirs.iter().map(|d| first_u64(d, DEVICE_MEM)).collect(),
        temperature: first_text(&device.dir, TEMPERATURE).and_then(|s| parse_temperature(&s)),
        power_percent: first_text(&device.dir, POWER).and_then(|s| parse_power(&s)),
        ecc_errors: ECC
            .iter()
            .filter_map(|&(path, memory, kind)| {
                Some(EccErrors {
                    memory,
                    kind,
                    count: first_u64(&device.dir, &[path])?,
                })
            })
            .collect(),
    }
}

impl Reading {
    /// Device memory in use: the sum over cores, when any core reports it.
    pub fn memory_used(&self) -> Option<u64> {
        let known: Vec<u64> = self.device_mem.iter().flatten().copied().collect();
        (!known.is_empty()).then(|| known.iter().sum())
    }
}

/// Share of the window between `prev` and `cur` the device's cores spent
/// executing, in percent (0–100). `None` without a usable window: too short,
/// no counters, or a counter that went backwards (the driver clears them
/// when the last process closes the device).
pub fn utilization(prev: &Reading, cur: &Reading) -> Option<f32> {
    let window_ps = cur.at.checked_duration_since(prev.at)?.as_nanos() as f64 * 1000.0;
    if window_ps <= 0.0 || prev.time_in_use_ps.len() != cur.time_in_use_ps.len() {
        return None;
    }
    let mut busy = 0.0;
    let mut cores = 0usize;
    for (a, b) in prev.time_in_use_ps.iter().zip(&cur.time_in_use_ps) {
        let (Some(a), Some(b)) = (a, b) else { continue };
        busy += b.checked_sub(*a)? as f64;
        cores += 1;
    }
    if cores == 0 {
        return None;
    }
    Some(((busy / (window_ps * cores as f64)) * 100.0).clamp(0.0, 100.0) as f32)
}

/// The hottest die in a `temperature` file (one value per line).
fn parse_temperature(text: &str) -> Option<f32> {
    text.lines()
        .filter_map(|l| l.trim().parse::<f32>().ok())
        .reduce(f32::max)
}

/// The average from a power record, `[<status>,]<epoch s>,<min %>,<max %>,<avg %>`.
/// A status other than `POWER_STATUS_VALID` means no usable value.
fn parse_power(text: &str) -> Option<f32> {
    let mut fields: Vec<&str> = text.trim().split(',').map(str::trim).collect();
    if fields.first()?.parse::<f64>().is_err() {
        if fields[0] != "POWER_STATUS_VALID" {
            return None;
        }
        fields.remove(0);
    }
    if fields.len() != 4 {
        return None;
    }
    fields[3]
        .parse::<f32>()
        .ok()
        .filter(|p| (0.0..=100.0).contains(p))
}

/// Device ids in a `connected_devices` file (`1, 3, 4` or one per line).
fn parse_ids(text: &str) -> Vec<u32> {
    text.split(|c: char| c == ',' || c.is_whitespace())
        .filter_map(|s| s.trim().parse().ok())
        .collect()
}

/// A process holding one or more Neuron devices open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Holder {
    /// Host process id.
    pub pid: u32,
    /// Indices into the device list, ascending.
    pub devices: Vec<usize>,
    /// Runtime version, from the `libnrt.so` file name it maps.
    pub runtime_version: Option<String>,
}

/// The result of a `/proc` scan for device holders.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HolderScan {
    /// Processes holding a device, by pid.
    pub holders: Vec<Holder>,
    /// Processes whose fd table could not be read (other users' processes
    /// when not root), any of which might hold a device.
    pub unreadable: usize,
}

/// Processes holding a device node open, from `/proc/<pid>/fd` link targets.
/// Reads links only; never opens a device.
pub fn scan_holders(root: &Path, devices: &[Device]) -> HolderScan {
    let nodes: Vec<String> = devices.iter().map(Device::dev_node).collect();
    let mut scan = HolderScan::default();
    let Ok(procs) = fs::read_dir(root.join("proc")) else {
        return scan;
    };
    for entry in procs.filter_map(|e| e.ok()) {
        let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse().ok()) else {
            continue;
        };
        let Ok(fds) = fs::read_dir(entry.path().join("fd")) else {
            scan.unreadable += 1;
            continue;
        };
        let held: BTreeSet<usize> = fds
            .filter_map(|fd| fs::read_link(fd.ok()?.path()).ok())
            .filter_map(|target| nodes.iter().position(|n| Path::new(n) == target))
            .collect();
        if !held.is_empty() {
            scan.holders.push(Holder {
                pid,
                devices: held.into_iter().collect(),
                runtime_version: mapped_runtime_version(root, pid),
            });
        }
    }
    scan.holders.sort_by_key(|h| h.pid);
    scan
}

/// The runtime version a process runs, from the versioned file name of the
/// `libnrt.so` it maps (`libnrt.so.2.36.47.0` → `2.36.47.0`). `None` when
/// the name carries no more than a major version.
pub fn mapped_runtime_version(root: &Path, pid: u32) -> Option<String> {
    let maps = fs::read_to_string(root.join("proc").join(pid.to_string()).join("maps")).ok()?;
    maps.lines()
        .filter_map(crate::tpu::maps_path)
        .filter_map(|p| p.rsplit('/').next()?.strip_prefix("libnrt.so."))
        .find(|v| v.matches('.').count() >= 2)
        .map(str::to_string)
}

fn first_text(dir: &Path, candidates: &[&str]) -> Option<String> {
    candidates.iter().find_map(|rel| read_trim(&dir.join(rel)))
}

fn first_u64(dir: &Path, candidates: &[&str]) -> Option<u64> {
    first_text(dir, candidates)?.parse().ok()
}

fn non_empty(path: &Path) -> Option<String> {
    read_trim(path).filter(|s| !s.is_empty())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::amdgpu::tests::FakeHost;
    use std::time::Duration;

    /// A Trainium2 device `n` with `cores` cores in the 2.32 driver layout.
    pub(crate) fn trn2(host: &FakeHost, n: u32, cores: u32) {
        let d = format!("{SYSFS_DIR}/neuron{n}");
        host.write(&format!("{d}/info/architecture/device_name"), "Trainium2\n");
        host.write(&format!("{d}/info/architecture/arch_type"), "NCv3\n");
        host.write(&format!("{d}/info/architecture/instance_type"), "Trn2\n");
        host.write(&format!("{d}/info/serial_number"), &format!("SN{n:04}\n"));
        host.write(&format!("{d}/info/connected_devices"), "1, 3, 4, 12\n");
        host.write(&format!("{d}/stats/hardware/temperature"), "41\n44\n");
        host.write(
            &format!("{d}/stats/hardware/power/utilization"),
            "POWER_STATUS_VALID,1798793000,20.00,61.50,35.25\n",
        );
        for c in 0..cores {
            set_core(host, n, c, 0, 1 << 30);
        }
    }

    pub(crate) fn set_core(host: &FakeHost, n: u32, core: u32, busy_ps: u64, mem: u64) {
        let d = format!("{SYSFS_DIR}/neuron{n}/neuron_core{core}/stats");
        host.write(
            &format!("{d}/application/other_info/nc_time_in_use/total"),
            &format!("{busy_ps}\n"),
        );
        host.write(
            &format!("{d}/memory_usage/device_mem/total"),
            &format!("{mem}\n"),
        );
    }

    #[test]
    fn discovers_devices_in_index_order_with_identity() {
        let host = FakeHost::new("neuron-discover");
        trn2(&host, 10, 8);
        trn2(&host, 2, 8);
        // Not a device directory.
        host.write(&format!("{SYSFS_DIR}/uevent"), "\n");
        let devices = discover(&host.root).unwrap();
        let idx: Vec<_> = devices.iter().map(|d| d.index).collect();
        assert_eq!(idx, [2, 10]);
        let d = &devices[0];
        assert_eq!(d.cores, (0..8).collect::<Vec<_>>());
        assert_eq!(d.model(), "AWS Trainium2");
        assert_eq!(d.arch_type.as_deref(), Some("NCv3"));
        assert_eq!(d.serial.as_deref(), Some("SN0002"));
        assert_eq!(d.connected, [1, 3, 4, 12]);
        assert_eq!(d.hbm_bytes(), Some(96 * GIB));
        assert_eq!(d.dev_node(), "/dev/neuron2");
        assert_eq!(d.pci_addr, None);
    }

    #[test]
    fn no_driver_is_a_soft_failure() {
        let host = FakeHost::new("neuron-none");
        assert!(matches!(discover(&host.root), Err(GpuError::NoDevices(_))));
        host.write(&format!("{SYSFS_DIR}/uevent"), "\n");
        assert!(matches!(discover(&host.root), Err(GpuError::NoDevices(_))));
    }

    #[test]
    fn reads_memory_temperature_and_power() {
        let host = FakeHost::new("neuron-read");
        trn2(&host, 0, 2);
        set_core(&host, 0, 1, 0, 3 << 30);
        let d = &discover(&host.root).unwrap()[0];
        let r = read(d);
        assert_eq!(r.memory_used(), Some(4 << 30));
        assert_eq!(r.temperature, Some(44.0));
        assert_eq!(r.power_percent, Some(35.25));
        assert_eq!(r.ecc_errors, []);
        host.write(
            &format!("{SYSFS_DIR}/neuron0/stats/hardware/mem_ecc_corrected"),
            "7\n",
        );
        assert_eq!(
            read(d).ecc_errors,
            [EccErrors {
                memory: "device",
                kind: "corrected",
                count: 7
            }]
        );
    }

    #[test]
    fn older_layout_paths_are_found() {
        let host = FakeHost::new("neuron-old");
        let d = format!("{SYSFS_DIR}/neuron0");
        host.write(
            &format!("{d}/info/architecture/device_name"),
            "Inferentia2\n",
        );
        host.write(
            &format!("{d}/neuron_core0/stats/other_info/nc_time_in_use/total"),
            "500\n",
        );
        host.write(
            &format!("{d}/stats/power/utilization"),
            "POWER_STATUS_VALID,1,1.0,2.0,1.5\n",
        );
        let dev = &discover(&host.root).unwrap()[0];
        let r = read(dev);
        assert_eq!(r.time_in_use_ps, [Some(500)]);
        assert_eq!(r.power_percent, Some(1.5));
        assert_eq!(r.memory_used(), None);
        assert_eq!(dev.hbm_bytes(), Some(32 * GIB));
    }

    #[test]
    fn invalid_power_and_unknown_product_stay_absent() {
        assert_eq!(parse_power("POWER_STATUS_NO_DATA,0,0,0,0"), None);
        assert_eq!(parse_power("POWER_STATUS_VALID,1,2"), None);
        assert_eq!(parse_power("POWER_STATUS_VALID,1,1,2,250"), None);
        assert_eq!(parse_power("POWER_STATUS_VALID,1,1,2,3"), Some(3.0));
        let dev = Device {
            index: 0,
            dir: PathBuf::new(),
            cores: vec![],
            device_name: Some("Trainium9".into()),
            arch_type: None,
            instance_type: None,
            serial: None,
            fw_build: None,
            connected: vec![],
            pci_addr: None,
        };
        // A product this build does not know: listed, capacity unknown.
        assert_eq!(dev.hbm_bytes(), None);
        assert_eq!(dev.model(), "AWS Trainium9");
        assert_eq!(
            Device {
                device_name: None,
                ..dev
            }
            .model(),
            "AWS Neuron device"
        );
    }

    #[test]
    fn utilization_is_busy_time_over_the_window() {
        let at = Instant::now();
        let reading = |offset_ms: u64, busy: [u64; 2]| Reading {
            at: at + Duration::from_millis(offset_ms),
            time_in_use_ps: busy.iter().map(|b| Some(*b)).collect(),
            device_mem: vec![],
            temperature: None,
            power_percent: None,
            ecc_errors: vec![],
        };
        // 1 s window: one core busy 750 ms, the other 250 ms → 50 %.
        let ms = 1_000_000_000; // picoseconds
        let u = utilization(&reading(0, [0, 0]), &reading(1000, [750 * ms, 250 * ms]));
        assert!((u.unwrap() - 50.0).abs() < 0.01);
        // A cleared counter gives no value rather than a huge one.
        assert_eq!(
            utilization(&reading(0, [900, 900]), &reading(1000, [10, 2000])),
            None
        );
        // No window.
        assert_eq!(utilization(&reading(0, [0, 0]), &reading(0, [1, 1])), None);
        // Over 100 % (clock skew between counter and wall time) is clamped.
        let u = utilization(&reading(0, [0, 0]), &reading(1000, [2000 * ms, 2000 * ms]));
        assert_eq!(u, Some(100.0));
    }

    #[test]
    fn finds_holders_and_their_runtime_version() {
        let host = FakeHost::new("neuron-holders");
        trn2(&host, 0, 1);
        trn2(&host, 1, 1);
        let devices = discover(&host.root).unwrap();
        host.symlink("proc/100/fd/5", "/dev/neuron1");
        host.symlink("proc/100/fd/6", "/dev/neuron0");
        host.symlink("proc/200/fd/3", "/dev/neuron10");
        host.symlink("proc/300/fd/0", "/dev/null");
        host.write(
            "proc/100/maps",
            "7f00-7f01 r-xp 00000000 08:01 42 /opt/aws/neuron/lib/libnrt.so.2.36.47.0\n",
        );
        let scan = scan_holders(&host.root, &devices);
        assert_eq!(
            scan.holders,
            [Holder {
                pid: 100,
                devices: vec![0, 1],
                runtime_version: Some("2.36.47.0".into()),
            }]
        );
        host.write(
            "proc/400/maps",
            "7f00-7f01 r-xp 00000000 08:01 42 /opt/aws/neuron/lib/libnrt.so.1\n",
        );
        assert_eq!(mapped_runtime_version(&host.root, 400), None);
    }

    #[test]
    fn driver_version_comes_from_the_module() {
        let host = FakeHost::new("neuron-version");
        assert_eq!(driver_version(&host.root), None);
        host.write(MODULE_VERSION, "2.32.27.0\n");
        assert_eq!(driver_version(&host.root).as_deref(), Some("2.32.27.0"));
    }

    #[test]
    fn busy_time_is_live_from_driver_2_30() {
        for (version, live) in [
            (Some("2.25.4.0"), false),
            (Some("2.29.0.0"), false),
            (Some("2.30.2.0"), true),
            (Some("2.32.27.0"), true),
            (Some("3.1.0.0"), true),
            (Some("dev"), true),
            (None, true),
        ] {
            assert_eq!(busy_time_is_live(version), live, "{version:?}");
        }
    }

    /// This module reads and never writes: no sysfs file (counters clear on
    /// write, `ctrl/reset` resets the device) and no device node.
    #[test]
    fn source_never_opens_for_write() {
        let src = include_str!("mod.rs");
        let body = src.split("#[cfg(test)]").next().unwrap();
        for banned in [
            "OpenOptions",
            "File::create",
            "fs::write",
            "File::open",
            "set_permissions",
        ] {
            assert!(!body.contains(banned), "neuron module uses {banned}");
        }
    }
}
