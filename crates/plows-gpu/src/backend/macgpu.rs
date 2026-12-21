//! GPUs on Intel Macs (built-in Intel, AMD Radeon, external GPUs), read from
//! the statistics each macOS GPU driver publishes in the IOKit registry.
//!
//! One backend per vendor, so `--amd` / `--intel` select them as on Linux. A
//! sampler thread owns every native handle; `refresh()` only copies the last
//! snapshot. No root, no subprocess, no vendor SDK.

use std::sync::Arc;

use crate::{
    DeviceMetrics, GpuBackend, GpuDevice, GpuDriverMetrics, GpuError, GpuProcessInfo, Result,
    Vendor,
};

/// What one sample of every same-vendor accelerator produced.
#[derive(Debug, Default)]
pub(crate) struct MacSample {
    metrics: Vec<DeviceMetrics>,
    processes: Vec<GpuProcessInfo>,
}

/// Read-only GPU telemetry for Intel Macs, one backend per GPU vendor.
pub struct MacGpuBackend {
    vendor: Vendor,
    devices: Vec<GpuDevice>,
    driver_version: Option<String>,
    sample: Arc<MacSample>,
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    sampler: super::sampler::Sampler<MacSample>,
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    started: std::time::Instant,
}

impl MacGpuBackend {
    /// Find this vendor's GPUs (`Vendor::Amd` or `Vendor::Intel`) and start a
    /// one-second sampler. `NoDevices` when the Mac has none.
    pub fn try_load(vendor: Vendor) -> Result<Self> {
        #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
        {
            let started = std::time::Instant::now();
            let (sampler, (devices, driver_version)) = super::sampler::Sampler::start(
                &format!("plows-mac-{}-sampler", vendor.as_str()),
                std::time::Duration::from_secs(1),
                move || imp::State::new(vendor),
                imp::State::sample,
            )?;
            Ok(Self {
                vendor,
                devices,
                driver_version,
                sample: Arc::new(MacSample::default()),
                sampler,
                started,
            })
        }
        #[cfg(not(all(target_os = "macos", target_arch = "x86_64")))]
        {
            let _ = vendor;
            Err(GpuError::Unsupported(
                "the macOS GPU driver backend is for Intel Macs".into(),
            ))
        }
    }

    fn metrics(&self, id: usize) -> Option<&DeviceMetrics> {
        self.sample.metrics.get(id)
    }
}

impl GpuBackend for MacGpuBackend {
    fn vendor(&self) -> Vendor {
        self.vendor
    }
    fn device_count(&self) -> usize {
        self.devices.len()
    }
    fn devices(&self) -> Vec<GpuDevice> {
        self.devices.clone()
    }
    fn refresh(&mut self) {
        #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
        {
            self.sample = self
                .sampler
                .latest(std::time::Duration::from_secs(3))
                .unwrap_or_default();
        }
    }
    fn wait_ready(&mut self, timeout: std::time::Duration) {
        // Per-process GPU time needs two samples one second apart.
        #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
        self.sampler.wait_newer(
            self.started + std::time::Duration::from_millis(900),
            timeout,
        );
        let _ = timeout;
        self.refresh();
    }
    fn utilization(&self, id: usize) -> Option<f32> {
        self.metrics(id)?.utilization
    }
    fn memory_used(&self, id: usize) -> Option<u64> {
        self.metrics(id)?.memory_used
    }
    fn memory_free(&self, id: usize) -> Option<u64> {
        self.metrics(id)?.memory_free
    }
    fn memory_total(&self, id: usize) -> Option<u64> {
        self.metrics(id)?.memory_total
    }
    fn temperature(&self, id: usize) -> Option<f32> {
        self.metrics(id)?.temperature
    }
    fn power_usage(&self, id: usize) -> Option<f32> {
        self.metrics(id)?.power_usage
    }
    fn fan_speed(&self, id: usize) -> Option<f32> {
        self.metrics(id)?.fan_speed
    }
    fn clock_graphics(&self, id: usize) -> Option<u32> {
        self.metrics(id)?.clock_graphics
    }
    fn clock_memory(&self, id: usize) -> Option<u32> {
        self.metrics(id)?.clock_memory
    }
    fn driver_version(&self) -> Option<String> {
        self.driver_version.clone()
    }
    fn collect_processes(&self) -> Vec<GpuProcessInfo> {
        self.sample.processes.clone()
    }
    fn driver_metrics(&self, id: usize) -> Option<GpuDriverMetrics> {
        self.metrics(id)?.driver.clone()
    }
}

#[cfg_attr(
    not(all(target_os = "macos", target_arch = "x86_64")),
    allow(dead_code)
)]
/// Build one device's snapshot from its driver statistics, falling back to
/// SMC readings for temperature and fan speed when the driver has none.
pub(crate) fn device_metrics(
    stats: &crate::macos::DriverStats,
    core_count: Option<u32>,
    smc_gpu_temperature: Option<f32>,
    smc_fan_percent: Option<f32>,
) -> DeviceMetrics {
    let total = match (stats.vram_used, stats.vram_free) {
        (Some(used), Some(free)) => used.checked_add(free),
        _ => None,
    };
    let driver = GpuDriverMetrics {
        renderer_utilization: stats.renderer_utilization,
        tiler_utilization: stats.tiler_utilization,
        shared_memory_in_use_bytes: stats.in_use_system_memory,
        shared_memory_allocated_bytes: stats.allocated_system_memory,
        recoveries: stats.recoveries,
        core_count,
        active_residency: None,
    };
    DeviceMetrics {
        utilization: stats.device_utilization,
        memory_used: stats.vram_used,
        memory_free: stats.vram_free,
        memory_total: total,
        temperature: stats.temperature.or(smc_gpu_temperature),
        power_usage: stats.power_watts,
        fan_speed: stats.fan_percent.or(smc_fan_percent),
        clock_graphics: stats.core_clock_mhz,
        clock_memory: stats.memory_clock_mhz,
        driver: (driver != GpuDriverMetrics::default()).then_some(driver),
        ..Default::default()
    }
}

#[cfg_attr(
    not(all(target_os = "macos", target_arch = "x86_64")),
    allow(dead_code)
)]
/// A stable identity: the PCI location when known, else the position.
pub(crate) fn device_identity(
    vendor: Vendor,
    index: usize,
    info: &crate::macos::AcceleratorInfo,
    stats: &crate::macos::DriverStats,
) -> GpuDevice {
    let model = info
        .model
        .clone()
        .unwrap_or_else(|| format!("{} GPU", vendor.as_str()));
    let uuid = match &info.pci_bus_id {
        Some(bus) => format!("macos-pci-{bus}"),
        None => format!("macos-{}-{index}", vendor.as_str()),
    };
    let mut device = GpuDevice::new(vendor, index, uuid, model);
    device.pci_bus_id = info.pci_bus_id.clone().unwrap_or_default();
    device.memory_total = match (stats.vram_used, stats.vram_free) {
        (Some(used), Some(free)) => used.checked_add(free),
        _ => None,
    };
    device
}

#[cfg(all(target_os = "macos", target_arch = "x86_64"))]
mod imp {
    use super::*;
    use crate::ffi::macos::{os_version, AccelReader, Smc};
    use crate::macos::{ProcessTracker, SensorRole};
    use std::time::Instant;

    /// The devices found at startup and the macOS version.
    type Discovery = (Vec<GpuDevice>, Option<String>);

    pub(super) struct State {
        vendor: Vendor,
        reader: AccelReader,
        smc: Option<Smc>,
        tracker: ProcessTracker,
        last: Option<Instant>,
    }

    impl State {
        pub(super) fn new(vendor: Vendor) -> Result<(Self, Discovery)> {
            let reader = AccelReader::new().ok_or_else(|| {
                GpuError::InitializationFailed("IOKit could not be loaded".into())
            })?;
            let devices: Vec<GpuDevice> = reader
                .read(false)
                .iter()
                .filter(|a| a.info.vendor == Some(vendor))
                .enumerate()
                .map(|(i, a)| device_identity(vendor, i, &a.info, &a.stats))
                .collect();
            if devices.is_empty() {
                return Err(GpuError::NoDevices(format!(
                    "no {} GPU in the IOKit registry",
                    vendor.as_str()
                )));
            }
            let state = Self {
                vendor,
                reader,
                smc: Smc::new(),
                tracker: ProcessTracker::default(),
                last: None,
            };
            Ok((state, (devices, os_version())))
        }

        pub(super) fn sample(&mut self) -> MacSample {
            let smc = self.smc.as_ref().map(Smc::refresh);
            let gpu_temp = smc
                .as_ref()
                .and_then(|r| r.average(|role| role == SensorRole::Gpu));
            let fans = smc.as_ref().and_then(|r| r.fan_percent());
            let now = Instant::now();
            let elapsed = self
                .last
                .replace(now)
                .map(|t| now.duration_since(t).as_secs_f64());
            let mut out = MacSample::default();
            let accelerators = self.reader.read(true);
            let mine = accelerators
                .iter()
                .filter(|a| a.info.vendor == Some(self.vendor));
            for (i, a) in mine.enumerate() {
                out.metrics
                    .push(device_metrics(&a.stats, a.info.core_count, gpu_temp, fans));
                out.processes
                    .extend(self.tracker.update(i as u32, &a.clients, elapsed));
            }
            out
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::macos::{AcceleratorInfo, DriverStats};

    #[test]
    fn dedicated_vram_and_fallbacks() {
        let stats = DriverStats {
            device_utilization: Some(62.0),
            vram_used: Some(2 << 30),
            vram_free: Some(6 << 30),
            power_watts: Some(31.5),
            core_clock_mhz: Some(1300),
            ..Default::default()
        };
        let m = device_metrics(&stats, None, Some(55.0), Some(40.0));
        assert_eq!(m.utilization, Some(62.0));
        assert_eq!(
            (m.memory_used, m.memory_total),
            (Some(2 << 30), Some(8 << 30))
        );
        assert_eq!(
            m.temperature,
            Some(55.0),
            "SMC GPU sensor when the driver has none"
        );
        assert_eq!(m.fan_speed, Some(40.0));
        assert!(m.driver.is_none(), "no shared-memory counters reported");

        let with_driver = DriverStats {
            temperature: Some(70.0),
            fan_percent: Some(20.0),
            ..stats
        };
        let m = device_metrics(&with_driver, None, Some(55.0), Some(40.0));
        assert_eq!((m.temperature, m.fan_speed), (Some(70.0), Some(20.0)));
    }

    #[test]
    fn shared_memory_gpu_never_reports_vram() {
        let stats = DriverStats {
            device_utilization: Some(5.0),
            in_use_system_memory: Some(512 << 20),
            ..Default::default()
        };
        let m = device_metrics(&stats, Some(24), None, None);
        assert_eq!((m.memory_used, m.memory_total), (None, None));
        let d = m.driver.unwrap();
        assert_eq!(d.shared_memory_in_use_bytes, Some(512 << 20));
        assert_eq!(d.core_count, Some(24));
    }

    #[test]
    fn identity_prefers_pci_location() {
        let info = AcceleratorInfo {
            vendor: Some(Vendor::Amd),
            model: Some("AMD Radeon Pro 5500M".into()),
            pci_bus_id: Some("0000:01:00.0".into()),
            core_count: None,
        };
        let stats = DriverStats {
            vram_used: Some(1),
            vram_free: Some(3),
            ..Default::default()
        };
        let d = device_identity(Vendor::Amd, 0, &info, &stats);
        assert_eq!(d.uuid, "macos-pci-0000:01:00.0");
        assert_eq!(d.pci_bus_id, "0000:01:00.0");
        assert_eq!(d.memory_total, Some(4));
        let bare = device_identity(
            Vendor::Intel,
            1,
            &AcceleratorInfo::default(),
            &DriverStats::default(),
        );
        assert_eq!(
            (bare.uuid.as_str(), bare.model.as_str()),
            ("macos-intel-1", "intel GPU")
        );
    }

    #[cfg(not(all(target_os = "macos", target_arch = "x86_64")))]
    #[test]
    fn unsupported_hosts_fail_soft() {
        assert!(matches!(
            MacGpuBackend::try_load(Vendor::Amd),
            Err(GpuError::Unsupported(_))
        ));
    }
}
