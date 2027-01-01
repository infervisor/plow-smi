//! Unified GPU/TPU collector backed by `plows-gpu` (NVML / amdgpu sysfs / Level Zero / libtpu).

use std::sync::Mutex;

use async_trait::async_trait;
use plows_gpu::{GpuBackend, GpuManager, GpuProcessInfo, NeuronBackend, Vendor};
use tracing::{debug, info, warn};

use crate::collector::{Collector, GpuSnapshot};
use crate::error::{ExporterError, Result};

/// Which vendors to include when collecting snapshots.
#[derive(Debug, Clone, Copy)]
pub struct VendorFilter {
    /// Include NVIDIA devices.
    pub nvidia: bool,
    /// Include AMD devices.
    pub amd: bool,
    /// Include Intel devices.
    pub intel: bool,
    /// Include Apple Silicon devices.
    pub apple: bool,
    /// Include Google Cloud TPU chips.
    pub tpu: bool,
    /// Include AWS Neuron devices (Trainium, Inferentia).
    pub neuron: bool,
}

impl VendorFilter {
    /// Enable every vendor.
    pub fn all() -> Self {
        Self {
            nvidia: true,
            amd: true,
            intel: true,
            apple: true,
            tpu: true,
            neuron: true,
        }
    }

    fn allows(self, vendor: Vendor) -> bool {
        match vendor {
            Vendor::Nvidia => self.nvidia,
            Vendor::Amd => self.amd,
            Vendor::Intel => self.intel,
            Vendor::Apple => self.apple,
            Vendor::Google => self.tpu,
            Vendor::Aws => self.neuron,
            _ => false,
        }
    }

    /// Whether at least one vendor is enabled.
    pub fn any(self) -> bool {
        self.nvidia || self.amd || self.intel || self.apple || self.tpu || self.neuron
    }
}

/// Single collector that discovers all GPU backends via `plows-gpu`.
pub struct GpuCollector {
    filter: VendorFilter,
    manager: Option<Mutex<GpuManager>>,
    device_count: usize,
    hostname: String,
}

impl GpuCollector {
    /// Create an uninitialized collector with the given vendor filter.
    pub fn new(filter: VendorFilter) -> Self {
        Self {
            filter,
            manager: None,
            device_count: 0,
            hostname: whoami::fallible::hostname().unwrap_or_else(|_| "unknown".into()),
        }
    }

    /// Driver or runtime-library version per vendor that reports one, e.g.
    /// `("nvidia", "550.54")` or `("google", "0.0.17")` for libtpu. Values can
    /// appear after startup (libtpu loads once a workload runs).
    pub fn backend_versions(&self) -> Vec<(&'static str, String)> {
        let Some(manager) = &self.manager else {
            return Vec::new();
        };
        let Ok(mgr) = manager.lock() else {
            return Vec::new();
        };
        mgr.backends()
            .iter()
            .filter(|b| self.vendor_allowed(b.vendor()))
            .filter_map(|b| Some((b.vendor().as_str(), b.driver_version()?)))
            .collect()
    }

    /// GPU processes from backends that support process enumeration.
    pub fn collect_gpu_processes(&self) -> Vec<GpuProcessInfo> {
        let Some(manager) = &self.manager else {
            return Vec::new();
        };
        let Ok(mgr) = manager.lock() else {
            return Vec::new();
        };
        mgr.collect_processes()
    }

    /// Compact summary of loaded backends, e.g. `nvidia:1 amd:2`.
    pub fn backend_summary(&self) -> String {
        let Some(manager) = &self.manager else {
            return String::new();
        };
        let Ok(mgr) = manager.lock() else {
            return String::new();
        };
        mgr.backends()
            .iter()
            .filter(|b| self.vendor_allowed(b.vendor()))
            .map(|b| format!("{}:{}", b.vendor().as_str(), b.device_count()))
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn vendor_allowed(&self, vendor: Vendor) -> bool {
        self.filter.allows(vendor)
    }

    /// Load the Neuron backend once its driver publishes devices. The `neuron`
    /// module can be loaded after this process starts (boot order, driver
    /// upgrade), and looking again is one directory read.
    fn load_late_neuron(&self, mgr: &mut GpuManager) {
        if !self.filter.neuron || mgr.backends().iter().any(|b| b.vendor() == Vendor::Aws) {
            return;
        }
        if let Ok(b) = NeuronBackend::try_load() {
            info!(
                devices = b.device_count(),
                "Neuron devices appeared after startup"
            );
            mgr.add_backend(Box::new(b));
        }
    }
}

#[async_trait]
impl Collector for GpuCollector {
    fn name(&self) -> &'static str {
        "gpu"
    }

    async fn init(&mut self) -> Result<usize> {
        if !self.filter.any() {
            return Err(ExporterError::Config(
                "no GPU vendors enabled in filter".into(),
            ));
        }

        let mgr = GpuManager::discover_filtered(|vendor| self.filter.allows(vendor));
        let count: usize = mgr
            .backends()
            .iter()
            .filter(|b| self.vendor_allowed(b.vendor()))
            .map(|b| b.device_count())
            .sum();

        // Without devices there is nothing to collect, except that the Neuron
        // driver may still be loaded (see `load_late_neuron`).
        let may_appear = self.filter.neuron && cfg!(target_os = "linux");
        if count == 0 && !may_appear {
            return Err(ExporterError::GpuInit(
                "no matching GPUs discovered via plows-gpu".into(),
            ));
        }

        if count == 0 {
            warn!("No accelerators found; still watching for the Neuron driver");
        }

        self.device_count = count;
        self.manager = Some(Mutex::new(mgr));
        Ok(count)
    }

    async fn collect(&self) -> Result<Vec<GpuSnapshot>> {
        let manager = self
            .manager
            .as_ref()
            .ok_or_else(|| ExporterError::GpuInit("GPU collector not initialized".into()))?;

        let mut mgr = manager
            .lock()
            .map_err(|_| ExporterError::GpuInit("GPU manager lock poisoned".into()))?;

        self.load_late_neuron(&mut mgr);
        mgr.refresh_all();

        let mut snapshots = Vec::with_capacity(self.device_count);
        let mut global_index = 0u32;
        for backend in mgr.backends() {
            if !self.vendor_allowed(backend.vendor()) {
                continue;
            }
            let vendor = backend.vendor().as_str();
            for (id, device) in backend.devices().into_iter().enumerate() {
                let Some(m) = backend.snapshot(id) else {
                    continue;
                };

                let mut snap = GpuSnapshot::new(
                    global_index,
                    vendor,
                    self.hostname.clone(),
                    device.model,
                    device.uuid,
                );
                global_index += 1;

                snap.gpu_utilization_percent = m.utilization.map(|v| v as i64);
                snap.memory_utilization_percent = m.memory_utilization.map(|v| v as i64);
                snap.memory_total_bytes = m.memory_total;
                snap.memory_used_bytes = m.memory_used;
                snap.memory_free_bytes = m.memory_free.or_else(|| {
                    let (total, used) = (m.memory_total?, m.memory_used?);
                    Some(total.saturating_sub(used))
                });
                snap.power_usage_mw = m.power_usage.map(|w| (w * 1000.0) as u64);
                snap.power_limit_mw = m.power_limit.map(|w| (w * 1000.0) as u64);
                snap.power_percent = backend.power_percent(id);
                snap.ecc_errors = backend.ecc_errors(id);
                snap.clock_core_mhz = m.clock_graphics;
                snap.clock_memory_mhz = m.clock_memory;
                snap.temperature_celsius = m.temperature.map(|t| t as i64);
                snap.fan_speed = m.fan_speed.map(|f| f as u32);
                snap.soc = m.soc;
                snap.notice = backend.telemetry_notice(id);
                snap.state = backend.telemetry_state(id);

                debug!(
                    index = snap.index,
                    vendor, "Collected GPU metrics via plows-gpu"
                );
                snapshots.push(snap);
            }
        }

        Ok(snapshots)
    }
}
