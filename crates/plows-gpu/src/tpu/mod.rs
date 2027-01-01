//! Google Cloud TPU discovery from PCI sysfs and `/proc`: no library, no FFI.
//!
//! Everything that identifies a TPU chip is public kernel state:
//!
//! - **Chips** are PCI functions with Google's vendor id (`0x1ae0`). The device
//!   id (plus the subsystem id for v2/v3, which share one) names the
//!   generation, so one host with several chips, or a mix of generations, is
//!   enumerated without libtpu.
//! - **Device nodes**: v2–v4 are driven by Google's `accel` driver
//!   (`/dev/accelN`); v5e and later are bound to `vfio-pci` and opened through
//!   `/dev/vfio/<iommu group>`.
//! - **Workloads** hold those nodes open, so a `/proc/<pid>/fd` scan says which
//!   process owns which chip, and its `/proc/<pid>/maps` says which `libtpu.so`
//!   it runs. Live telemetry needs that library (see [`crate::ffi::libtpu`]):
//!   a vfio-bound chip publishes no counters in sysfs, and HBM use and duty
//!   cycle are runtime state that exists only inside the workload.
//!
//! Every path is resolved under the host root ([`crate::amdgpu::HOST_ROOT_ENV`]).

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use crate::amdgpu::read_trim;
use crate::error::{GpuError, Result};

/// Google's PCI vendor id.
pub const GOOGLE_PCI_VENDOR: u16 = 0x1ae0;

/// PCI base class "processing accelerator" (`0x12`).
const PCI_CLASS_ACCELERATOR: u8 = 0x12;

const GIB: u64 = 1 << 30;

/// TPU chip generation, decoded from PCI identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Generation {
    /// TPU v2.
    V2,
    /// TPU v3.
    V3,
    /// TPU v4.
    V4,
    /// TPU v5e (v5 lite).
    V5e,
    /// TPU v5p.
    V5p,
    /// TPU v6e (Trillium).
    V6e,
    /// A Google accelerator whose device id this build does not know yet.
    Unknown {
        /// PCI device id.
        device: u16,
    },
}

impl Generation {
    /// Decode a Google PCI function. `None` when it is not a TPU (gVNIC,
    /// NVMe and other Google virtual devices share the vendor id).
    pub fn from_pci(device: u16, subsystem: u16, class: u32) -> Option<Self> {
        Some(match (device, subsystem) {
            (0x0027, 0x004e) => Self::V2,
            (0x0027, 0x004f) => Self::V3,
            (0x005e, _) => Self::V4,
            (0x0063, _) => Self::V5e,
            (0x0062, _) => Self::V5p,
            (0x006f, _) => Self::V6e,
            // A newer chip still announces itself as an accelerator.
            _ if (class >> 16) as u8 == PCI_CLASS_ACCELERATOR => Self::Unknown { device },
            _ => return None,
        })
    }

    /// Short generation name, as in accelerator types (`v6e-8`).
    pub fn name(self) -> String {
        match self {
            Self::V2 => "v2".into(),
            Self::V3 => "v3".into(),
            Self::V4 => "v4".into(),
            Self::V5e => "v5e".into(),
            Self::V5p => "v5p".into(),
            Self::V6e => "v6e".into(),
            Self::Unknown { device } => format!("unknown-{device:04x}"),
        }
    }

    /// Product name for display.
    pub fn model(self) -> String {
        match self {
            Self::V6e => "Google TPU v6e (Trillium)".into(),
            Self::Unknown { device } => format!("Google TPU (device {device:#06x})"),
            known => format!("Google TPU {}", known.name()),
        }
    }

    /// HBM per chip from the published specifications. The runtime's own
    /// figure replaces it whenever a workload reports one.
    pub fn hbm_bytes(self) -> Option<u64> {
        Some(match self {
            Self::V2 | Self::V5e => 16 * GIB,
            Self::V3 | Self::V4 | Self::V6e => 32 * GIB,
            Self::V5p => 95 * GIB,
            Self::Unknown { .. } => return None,
        })
    }
}

/// One TPU chip (one PCI function).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chip {
    /// PCI address, `dddd:bb:dd.f`.
    pub pci_addr: String,
    /// Decoded generation.
    pub generation: Generation,
    /// PCI device id.
    pub device_id: u16,
    /// PCI subsystem device id.
    pub subsystem_id: u16,
    /// Bound kernel driver (`vfio-pci`, `accel`, …), if any.
    pub driver: Option<String>,
    /// NUMA node, when the platform reports one.
    pub numa_node: Option<u32>,
    /// Device nodes a workload opens to use this chip, as seen inside its
    /// mount namespace (`/dev/vfio/0`, `/dev/accel0`).
    pub dev_nodes: Vec<String>,
}

/// A process holding one or more chips open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Holder {
    /// Host process id.
    pub pid: u32,
    /// Indices into the chip list, ascending.
    pub chips: Vec<usize>,
}

/// Every TPU chip on the host, ordered by PCI address (the order libtpu
/// numbers them in).
pub fn discover(root: &Path) -> Result<Vec<Chip>> {
    let dir = root.join("sys/bus/pci/devices");
    let entries = fs::read_dir(&dir)
        .map_err(|e| GpuError::NoDevices(format!("no PCI sysfs ({}: {e})", dir.display())))?;
    let mut chips: Vec<Chip> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| probe(&e.path(), e.file_name().to_str()?))
        .collect();
    if chips.is_empty() {
        return Err(GpuError::NoDevices("no Google TPU PCI device".into()));
    }
    chips.sort_by(|a, b| a.pci_addr.cmp(&b.pci_addr));
    Ok(chips)
}

fn probe(dir: &Path, addr: &str) -> Option<Chip> {
    if read_hex(&dir.join("vendor"))? != GOOGLE_PCI_VENDOR as u32 {
        return None;
    }
    let device_id = read_hex(&dir.join("device"))? as u16;
    let subsystem_id = read_hex(&dir.join("subsystem_device")).unwrap_or(0) as u16;
    let class = read_hex(&dir.join("class")).unwrap_or(0);
    let generation = Generation::from_pci(device_id, subsystem_id, class)?;
    let driver = link_name(&dir.join("driver"));
    let mut dev_nodes = Vec::new();
    if driver.as_deref() == Some("vfio-pci") {
        if let Some(group) = link_name(&dir.join("iommu_group")) {
            dev_nodes.push(format!("/dev/vfio/{group}"));
            dev_nodes.push(format!("/dev/vfio/noiommu-{group}"));
        }
        // Kernels with VFIO device cdevs (6.6+) also offer
        // /dev/vfio/devices/vfioN, listed under <pci dir>/vfio-dev.
        dev_nodes.extend(
            class_devices(&dir.join("vfio-dev"), "vfio")
                .into_iter()
                .map(|n| format!("/dev/vfio/devices/{n}")),
        );
    }
    // Class devices sit under their parent: <pci dir>/accel/accelN.
    dev_nodes.extend(
        class_devices(&dir.join("accel"), "accel")
            .into_iter()
            .map(|n| format!("/dev/{n}")),
    );
    Some(Chip {
        pci_addr: addr.to_string(),
        generation,
        device_id,
        subsystem_id,
        driver,
        // The kernel writes -1 when the platform has no NUMA information.
        numa_node: read_trim(&dir.join("numa_node")).and_then(|s| s.parse().ok()),
        dev_nodes,
    })
}

/// Sorted names under `dir` that start with `prefix`.
fn class_devices(dir: &Path, prefix: &str) -> Vec<String> {
    let Ok(nodes) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = nodes
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| n.starts_with(prefix))
        .collect();
    names.sort();
    names
}

/// Whether a workload has the chip open, read without privileges.
///
/// `vfio-pci` enables the PCI device only while a user holds its group open,
/// so its world-readable `enable` count answers this even when the holder is
/// another user's process that `/proc` hides. `None` for other drivers, which
/// keep their device enabled.
pub fn in_use(root: &Path, chip: &Chip) -> Option<bool> {
    if chip.driver.as_deref() != Some("vfio-pci") {
        return None;
    }
    let dir = root.join("sys/bus/pci/devices").join(&chip.pci_addr);
    read_trim(&dir.join("enable"))?
        .parse::<u32>()
        .ok()
        .map(|n| n > 0)
}

/// Processes holding any chip open, by pid. Other users' fd tables are
/// unreadable without privileges, so their workloads are skipped quietly.
pub fn holders(root: &Path, chips: &[Chip]) -> Vec<Holder> {
    scan_holders(root, chips).holders
}

/// The result of a `/proc` scan for chip holders.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HolderScan {
    /// Processes holding a chip, by pid.
    pub holders: Vec<Holder>,
    /// Processes whose fd table could not be read (other users' processes
    /// when not root), any of which might hold a chip.
    pub unreadable: usize,
}

/// Like [`holders`], also counting processes that could not be inspected.
pub fn scan_holders(root: &Path, chips: &[Chip]) -> HolderScan {
    // A node may open several chips (functions sharing an IOMMU group).
    let mut by_node: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, chip) in chips.iter().enumerate() {
        for node in &chip.dev_nodes {
            by_node.entry(node.as_str()).or_default().push(i);
        }
    }
    let mut scan = HolderScan::default();
    if by_node.is_empty() {
        return scan;
    }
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
            .filter_map(|target| by_node.get(target.to_str()?))
            .flatten()
            .copied()
            .collect();
        if !held.is_empty() {
            scan.holders.push(Holder {
                pid,
                chips: held.into_iter().collect(),
            });
        }
    }
    scan.holders.sort_by_key(|h| h.pid);
    scan
}

/// The `libtpu.so` a process has mapped, as a path openable from here:
/// through `/proc/<pid>/root`, so a workload in another container or a
/// virtualenv is found without knowing where it was installed.
pub fn mapped_libtpu(root: &Path, pid: u32) -> Option<PathBuf> {
    let proc_dir = root.join("proc").join(pid.to_string());
    let maps = fs::read_to_string(proc_dir.join("maps")).ok()?;
    let path = maps
        .lines()
        .filter_map(maps_path)
        .find(|path| is_libtpu(path))?
        .trim_start_matches('/');
    // Through the process's root when this user may (another container);
    // a process that is not dumpable hides it, but shares the host's view
    // when it runs in the host's mount namespace.
    let via_proc = proc_dir.join("root").join(path);
    if via_proc.is_file() {
        Some(via_proc)
    } else {
        Some(root.join(path)).filter(|p| p.is_file())
    }
}

/// The path column of a `/proc/<pid>/maps` line: everything after the fifth
/// field, so paths containing spaces stay whole.
pub(crate) fn maps_path(line: &str) -> Option<&str> {
    let mut rest = line;
    for _ in 0..5 {
        rest = rest.trim_start();
        rest = &rest[rest.find(char::is_whitespace)?..];
    }
    let path = rest.trim();
    path.starts_with('/').then_some(path)
}

/// Matches `libtpu.so` and versioned names such as `libtpu.so.1`, never
/// `libtpu_foo.so`.
pub(crate) fn is_libtpu(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    name == "libtpu.so" || name.starts_with("libtpu.so.")
}

fn read_hex(path: &Path) -> Option<u32> {
    let s = read_trim(path)?;
    u32::from_str_radix(s.trim_start_matches("0x"), 16).ok()
}

fn link_name(path: &Path) -> Option<String> {
    fs::read_link(path)
        .ok()?
        .file_name()?
        .to_str()
        .map(str::to_string)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::amdgpu::tests::FakeHost;

    /// A chip at `addr`: v6e on vfio group `group`, or v4 on `accelN`.
    pub(crate) fn tpu(host: &FakeHost, addr: &str, device: &str, node: Node) {
        let d = format!("sys/bus/pci/devices/{addr}");
        for (f, v) in [
            ("vendor", "0x1ae0"),
            ("device", device),
            ("subsystem_device", "0x00d1"),
            ("class", "0x120000"),
            ("numa_node", "0"),
            ("enable", "0"),
        ] {
            host.write(&format!("{d}/{f}"), &format!("{v}\n"));
        }
        let dir = host.root.join(&d);
        match node {
            Node::Vfio(group) => {
                host.symlink(&format!("{d}/driver"), "../../../bus/pci/drivers/vfio-pci");
                host.symlink(
                    &format!("{d}/iommu_group"),
                    &format!("../../../kernel/iommu_groups/{group}"),
                );
            }
            Node::Accel(n) => fs::create_dir_all(dir.join(format!("accel/accel{n}"))).unwrap(),
        }
    }

    pub(crate) enum Node {
        Vfio(u32),
        Accel(u32),
    }

    #[test]
    fn decodes_generations_and_ignores_other_google_devices() {
        assert_eq!(
            Generation::from_pci(0x006f, 0x00d1, 0x120000),
            Some(Generation::V6e)
        );
        assert_eq!(
            Generation::from_pci(0x0027, 0x004f, 0xff0000),
            Some(Generation::V3)
        );
        assert_eq!(Generation::from_pci(0x0062, 0, 0), Some(Generation::V5p));
        // gVNIC and NVMe share the vendor id but are not accelerators.
        assert_eq!(Generation::from_pci(0x0042, 0, 0x020000), None);
        assert_eq!(Generation::from_pci(0x001f, 0, 0x010802), None);
        let next = Generation::from_pci(0x00aa, 0, 0x120000).unwrap();
        assert_eq!(next, Generation::Unknown { device: 0xaa });
        assert_eq!(next.hbm_bytes(), None);
        assert_eq!(next.model(), "Google TPU (device 0x00aa)");
        assert_eq!(Generation::V5e.model(), "Google TPU v5e");
        assert_eq!(Generation::V5p.hbm_bytes(), Some(95 * GIB));
    }

    #[test]
    fn maps_paths_keep_spaces() {
        let line = "7f00-7f01 r-xp 00000000 08:01 42    /opt/my env/libtpu/libtpu.so";
        assert_eq!(maps_path(line), Some("/opt/my env/libtpu/libtpu.so"));
        assert_eq!(maps_path("7f00-7f01 rw-p 00000000 00:00 0 "), None);
        assert_eq!(maps_path("7f00-7f01 rw-p 00000000 00:00 0   [heap]"), None);
    }

    #[test]
    fn vfio_cdevs_and_shared_groups_find_every_holder() {
        let host = FakeHost::new("tpu-cdev");
        tpu(&host, "0000:00:05.0", "0x006f", Node::Vfio(2));
        tpu(&host, "0000:00:06.0", "0x006f", Node::Vfio(2));
        host.write(
            "sys/bus/pci/devices/0000:00:05.0/vfio-dev/vfio0/dev",
            "511:0\n",
        );
        let chips = discover(&host.root).unwrap();
        assert!(chips[0]
            .dev_nodes
            .contains(&"/dev/vfio/devices/vfio0".to_string()));
        host.symlink("proc/10/fd/3", "/dev/vfio/devices/vfio0");
        // Both chips share IOMMU group 2: holding it holds both.
        host.symlink("proc/11/fd/3", "/dev/vfio/2");
        let found = holders(&host.root, &chips);
        assert_eq!(
            found,
            [
                Holder {
                    pid: 10,
                    chips: vec![0]
                },
                Holder {
                    pid: 11,
                    chips: vec![0, 1]
                }
            ]
        );
    }

    #[test]
    fn discovers_chips_in_pci_order_with_their_device_nodes() {
        let host = FakeHost::new("tpu-discover");
        tpu(&host, "0000:00:06.0", "0x006f", Node::Vfio(3));
        tpu(&host, "0000:00:05.0", "0x006f", Node::Vfio(2));
        tpu(&host, "0000:00:07.0", "0x005e", Node::Accel(1));
        // A gVNIC beside them.
        host.write("sys/bus/pci/devices/0000:00:04.0/vendor", "0x1ae0\n");
        host.write("sys/bus/pci/devices/0000:00:04.0/device", "0x0042\n");
        host.write("sys/bus/pci/devices/0000:00:04.0/class", "0x020000\n");

        let chips = discover(&host.root).unwrap();
        let addrs: Vec<_> = chips.iter().map(|c| c.pci_addr.as_str()).collect();
        assert_eq!(addrs, ["0000:00:05.0", "0000:00:06.0", "0000:00:07.0"]);
        assert_eq!(chips[0].generation, Generation::V6e);
        assert_eq!(chips[0].driver.as_deref(), Some("vfio-pci"));
        assert_eq!(chips[0].dev_nodes[0], "/dev/vfio/2");
        assert_eq!(chips[0].numa_node, Some(0));
        assert_eq!(chips[2].generation, Generation::V4);
        assert_eq!(chips[2].dev_nodes, ["/dev/accel1"]);

        assert_eq!(in_use(&host.root, &chips[0]), Some(false));
        host.write("sys/bus/pci/devices/0000:00:05.0/enable", "1\n");
        assert_eq!(in_use(&host.root, &chips[0]), Some(true));
        // The accel driver keeps its device enabled: no answer from sysfs.
        assert_eq!(in_use(&host.root, &chips[2]), None);
    }

    #[test]
    fn no_tpu_is_a_soft_failure() {
        let host = FakeHost::new("tpu-none");
        host.write("sys/bus/pci/devices/0000:00:04.0/vendor", "0x8086\n");
        assert!(matches!(discover(&host.root), Err(GpuError::NoDevices(_))));
    }

    #[test]
    fn finds_holders_and_the_libtpu_they_map() {
        let host = FakeHost::new("tpu-holders");
        tpu(&host, "0000:00:05.0", "0x006f", Node::Vfio(2));
        tpu(&host, "0000:00:06.0", "0x006f", Node::Vfio(3));
        let chips = discover(&host.root).unwrap();
        host.symlink("proc/100/fd/7", "/dev/vfio/3");
        host.symlink("proc/100/fd/8", "/dev/vfio/vfio");
        host.symlink("proc/200/fd/3", "/dev/vfio/2");
        host.symlink("proc/200/fd/4", "/dev/vfio/3");
        host.symlink("proc/300/fd/0", "/dev/null");
        host.write(
            "proc/100/maps",
            "7f00-7f01 r-xp 00000000 08:01 42 /venv/lib/python3.12/site-packages/libtpu/libtpu.so\n\
             7f02-7f03 r--p 00000000 08:01 43 /usr/lib/libtpu_other.so\n",
        );

        let held = holders(&host.root, &chips);
        assert_eq!(
            held,
            [
                Holder {
                    pid: 100,
                    chips: vec![1]
                },
                Holder {
                    pid: 200,
                    chips: vec![0, 1]
                },
            ]
        );
        // Nothing at that path (yet): no candidate.
        assert_eq!(mapped_libtpu(&host.root, 100), None);
        // Seen from the host when the process root is not readable...
        let lib = "venv/lib/python3.12/site-packages/libtpu/libtpu.so";
        host.write(lib, "elf");
        assert_eq!(mapped_libtpu(&host.root, 100), Some(host.root.join(lib)));
        // ...and through the process's root when it is.
        host.write(&format!("proc/100/root/{lib}"), "elf");
        assert_eq!(
            mapped_libtpu(&host.root, 100),
            Some(host.root.join("proc/100/root").join(lib))
        );
        assert_eq!(mapped_libtpu(&host.root, 200), None);
        assert!(is_libtpu("/x/libtpu.so.1") && !is_libtpu("/x/libtpu_other.so"));
    }
}
