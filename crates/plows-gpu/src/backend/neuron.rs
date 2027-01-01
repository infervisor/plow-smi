//! AWS Neuron backend (Trainium, Inferentia): everything from the driver's
//! sysfs and `/proc`, with no library and no device open ([`crate::neuron`]).
//!
//! Reads are small file reads, so `refresh()` reads synchronously, like AMD.
//! Utilization is a rate of the cores' accumulated busy time, so it needs two
//! readings at least [`MIN_WINDOW`] apart: the first refresh sets a baseline,
//! and later ones report the rate since the previous reading.
//! [`GpuBackend::wait_ready`] waits out that first window for one-shot callers.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::device::{GpuDevice, Vendor};
use crate::error::Result;
use crate::metrics::{EccErrors, GpuBackend};
use crate::neuron::{self, Device, Reading};
use crate::process::GpuProcessInfo;

/// Shortest window a utilization value is computed over. A shorter one keeps
/// the previous baseline, so back-to-back refreshes do not produce noise.
pub const MIN_WINDOW: Duration = Duration::from_millis(500);

/// One device's state between refreshes.
#[derive(Debug, Clone, Default)]
struct DeviceState {
    /// Baseline for the next utilization value.
    baseline: Option<Reading>,
    /// Latest reading.
    current: Option<Reading>,
    /// Utilization over the last completed window.
    utilization: Option<f32>,
}

/// Neuron backend for every device on the host.
pub struct NeuronBackend {
    root: PathBuf,
    devices: Vec<Device>,
    identities: Vec<GpuDevice>,
    states: Vec<DeviceState>,
    driver_version: Option<String>,
    /// See [`neuron::busy_time_is_live`].
    busy_time_is_live: bool,
}

impl NeuronBackend {
    /// Enumerate Neuron devices under the host root and take a first reading.
    pub fn try_load() -> Result<Self> {
        Self::with_root(crate::amdgpu::host_root())
    }

    fn with_root(root: PathBuf) -> Result<Self> {
        let devices = neuron::discover(&root)?;
        let identities = devices.iter().enumerate().map(identity).collect();
        let states = vec![DeviceState::default(); devices.len()];
        let driver_version = neuron::driver_version(&root);
        let busy_time_is_live = neuron::busy_time_is_live(driver_version.as_deref());
        let mut backend = Self {
            busy_time_is_live,
            root,
            devices,
            identities,
            states,
            driver_version,
        };
        backend.refresh();
        Ok(backend)
    }

    /// Devices on this host, without reading live values (for callers that
    /// only need identities, such as capability reports).
    pub fn discover_devices() -> Result<Vec<GpuDevice>> {
        let devices = neuron::discover(&crate::amdgpu::host_root())?;
        Ok(devices.iter().enumerate().map(identity).collect())
    }

    /// NeuronCores on device `id`.
    pub fn core_count(&self, id: usize) -> Option<usize> {
        self.devices.get(id).map(|d| d.cores.len())
    }

    fn reading(&self, id: usize) -> Option<&Reading> {
        self.states.get(id)?.current.as_ref()
    }

    fn state(&self, id: usize) -> Option<(&'static str, Option<String>)> {
        let s = self.states.get(id)?;
        if !self.busy_time_is_live {
            return Some((
                "no util",
                Some(format!(
                    "Neuron driver {} publishes utilization only after a workload exits; 2.30 or later publishes it live",
                    self.driver_version.as_deref().unwrap_or("(unknown)")
                )),
            ));
        }
        if s.utilization.is_some() {
            return Some(("live", None));
        }
        let counters = s
            .current
            .as_ref()
            .is_some_and(|r| r.time_in_use_ps.iter().any(Option::is_some));
        Some(if !counters {
            (
                "no util",
                Some("the Neuron driver publishes no per-core busy time for this device".into()),
            )
        } else {
            (
                "wait",
                Some("utilization needs a second reading; it appears on the next refresh".into()),
            )
        })
    }
}

fn identity((index, d): (usize, &Device)) -> GpuDevice {
    let uuid = match &d.serial {
        Some(serial) => format!("NEURON-{serial}"),
        None => format!("NEURON-{}", d.index),
    };
    let mut g = GpuDevice::new(Vendor::Aws, index, uuid, d.model());
    g.pci_bus_id = d.pci_addr.clone().unwrap_or_default();
    g.architecture = d.arch_type.clone().unwrap_or_default();
    g.memory_total = d.hbm_bytes();
    g.serial = d.serial.clone();
    g
}

impl GpuBackend for NeuronBackend {
    fn vendor(&self) -> Vendor {
        Vendor::Aws
    }

    fn device_count(&self) -> usize {
        self.devices.len()
    }

    fn devices(&self) -> Vec<GpuDevice> {
        self.identities.clone()
    }

    fn refresh(&mut self) {
        for (device, state) in self.devices.iter().zip(self.states.iter_mut()) {
            let reading = neuron::read(device);
            match &state.baseline {
                Some(base) if reading.at.duration_since(base.at) >= MIN_WINDOW => {
                    state.utilization = self
                        .busy_time_is_live
                        .then(|| neuron::utilization(base, &reading))
                        .flatten();
                    state.baseline = Some(reading.clone());
                }
                Some(_) => {}
                None => state.baseline = Some(reading.clone()),
            }
            state.current = Some(reading);
        }
    }

    /// Wait out the first utilization window, at most `timeout`.
    fn wait_ready(&mut self, timeout: Duration) {
        if !self.busy_time_is_live {
            return;
        }
        let Some(since) = self
            .states
            .iter()
            .filter(|s| s.utilization.is_none())
            .filter_map(|s| s.baseline.as_ref().map(|b| b.at))
            .min()
        else {
            return;
        };
        let due = since + MIN_WINDOW;
        let now = Instant::now();
        if due > now {
            std::thread::sleep((due - now).min(timeout));
        }
        self.refresh();
    }

    /// Share of time the device's NeuronCores were executing.
    fn utilization(&self, id: usize) -> Option<f32> {
        self.states.get(id)?.utilization
    }

    /// Device memory allocated across the device's cores.
    fn memory_used(&self, id: usize) -> Option<u64> {
        self.reading(id)?.memory_used()
    }

    /// Specified HBM for the product; the driver does not publish capacity.
    fn memory_total(&self, id: usize) -> Option<u64> {
        self.identities.get(id)?.memory_total
    }

    fn memory_free(&self, id: usize) -> Option<u64> {
        Some(self.memory_total(id)?.saturating_sub(self.memory_used(id)?))
    }

    /// Hottest die.
    fn temperature(&self, id: usize) -> Option<f32> {
        self.reading(id)?.temperature
    }

    /// Not in watts: the driver reports power as a share of the board's
    /// maximum (see [`GpuBackend::power_percent`]).
    fn power_usage(&self, _id: usize) -> Option<f32> {
        None
    }

    /// Average over the driver's last window (about a minute).
    fn power_percent(&self, id: usize) -> Option<f32> {
        self.reading(id)?.power_percent
    }

    fn ecc_errors(&self, id: usize) -> Vec<EccErrors> {
        self.reading(id)
            .map(|r| r.ecc_errors.clone())
            .unwrap_or_default()
    }

    fn fan_speed(&self, _id: usize) -> Option<f32> {
        None
    }

    fn clock_graphics(&self, _id: usize) -> Option<u32> {
        None
    }

    fn clock_memory(&self, _id: usize) -> Option<u32> {
        None
    }

    /// Neuron kernel driver version.
    fn driver_version(&self) -> Option<String> {
        self.driver_version.clone()
    }

    fn telemetry_notice(&self, id: usize) -> Option<String> {
        self.state(id)?.1
    }

    fn telemetry_state(&self, id: usize) -> Option<&'static str> {
        Some(self.state(id)?.0)
    }

    /// Processes holding a device node open. Per-process memory needs the
    /// driver's data store, which this backend does not open, so memory is 0
    /// (unknown). Other users' processes need root to inspect.
    fn collect_processes(&self) -> Vec<GpuProcessInfo> {
        neuron::scan_holders(&self.root, &self.devices)
            .holders
            .into_iter()
            .flat_map(|h| {
                h.devices.into_iter().map(move |d| GpuProcessInfo {
                    pid: h.pid,
                    gpu_index: d as u32,
                    gpu_memory_bytes: 0,
                    process_type: "C".into(),
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::amdgpu::tests::FakeHost;
    use crate::neuron::tests::{set_core, trn2};

    #[test]
    fn lists_devices_with_identity_and_live_values() {
        let host = FakeHost::new("neuron-backend");
        trn2(&host, 0, 2);
        trn2(&host, 1, 2);
        host.write("sys/module/neuron/version", "2.32.27.0\n");
        let mut b = NeuronBackend::with_root(host.root.clone()).unwrap();
        assert_eq!(b.vendor(), Vendor::Aws);
        assert_eq!(b.device_count(), 2);
        let d = &b.devices()[1];
        assert_eq!(d.model, "AWS Trainium2");
        assert_eq!(d.uuid, "NEURON-SN0001");
        assert_eq!(d.architecture, "NCv3");
        assert_eq!(b.driver_version().as_deref(), Some("2.32.27.0"));
        assert_eq!(b.memory_used(0), Some(2 << 30));
        assert_eq!(b.memory_total(0), Some(96 << 30));
        assert_eq!(b.memory_free(0), Some(94 << 30));
        assert_eq!(b.temperature(0), Some(44.0));
        assert_eq!(b.power_percent(0), Some(35.25));
        assert_eq!(b.power_usage(0), None);
        assert_eq!(b.core_count(0), Some(2));

        // One reading so far: utilization waits for a window.
        assert_eq!(b.utilization(0), None);
        assert_eq!(b.telemetry_state(0), Some("wait"));
        // Both cores fully busy from here on (busy time grows by 10¹² ps/s).
        let start = Instant::now();
        set_core(&host, 0, 0, 10u64.pow(13), 1 << 30);
        set_core(&host, 0, 1, 10u64.pow(13), 1 << 30);
        b.wait_ready(Duration::from_secs(2));
        assert!(start.elapsed() < Duration::from_secs(2));
        // The counters jumped by 10 s of busy time within ~0.5 s: clamped.
        assert_eq!(b.utilization(0), Some(100.0));
        assert_eq!(b.telemetry_state(0), Some("live"));
        assert_eq!(b.telemetry_notice(0), None);
        // Device 1 did not move: idle.
        assert_eq!(b.utilization(1), Some(0.0));
    }

    /// An old driver's counter stands still under load and jumps when the
    /// workload exits: neither the 0 % nor the 100 % may be reported.
    #[test]
    fn a_driver_without_live_busy_time_reports_no_utilization() {
        let host = FakeHost::new("neuron-old-driver");
        trn2(&host, 0, 1);
        host.write("sys/module/neuron/version", "2.25.4.0\n");
        let mut b = NeuronBackend::with_root(host.root.clone()).unwrap();
        for busy_ps in [0, 10u64.pow(13)] {
            set_core(&host, 0, 0, busy_ps, 1 << 30);
            std::thread::sleep(MIN_WINDOW);
            b.refresh();
            assert_eq!(b.utilization(0), None);
        }
        assert_eq!(b.telemetry_state(0), Some("no util"));
        assert!(b.telemetry_notice(0).unwrap().contains("2.25.4.0"));
        assert_eq!(b.memory_used(0), Some(1 << 30));
    }

    #[test]
    fn processes_come_from_device_node_holders() {
        let host = FakeHost::new("neuron-procs");
        trn2(&host, 0, 1);
        trn2(&host, 1, 1);
        host.symlink("proc/4242/fd/9", "/dev/neuron1");
        let b = NeuronBackend::with_root(host.root.clone()).unwrap();
        assert_eq!(
            b.collect_processes(),
            [GpuProcessInfo {
                pid: 4242,
                gpu_index: 1,
                gpu_memory_bytes: 0,
                process_type: "C".into(),
            }]
        );
    }

    #[test]
    fn a_device_without_busy_counters_says_so() {
        let host = FakeHost::new("neuron-nocounters");
        host.write(
            &format!(
                "{}/neuron0/info/architecture/device_name",
                neuron::SYSFS_DIR
            ),
            "Trainium2\n",
        );
        let b = NeuronBackend::with_root(host.root.clone()).unwrap();
        assert_eq!(b.telemetry_state(0), Some("no util"));
    }
}
