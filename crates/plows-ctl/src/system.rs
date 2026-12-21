//! The real machine: cpufreq sysfs, the macOS power mode, plus the plows-gpu
//! vendor backends.

use plows_gpu::{
    AmdBackend, AppleBackend, GpuBackend, GpuDevice, IntelBackend, MacGpuBackend, NvidiaBackend,
    PowerLimits, TpuBackend, Vendor,
};

use crate::apply::PowerControl;
use crate::caps::{GpuCaps, NodeCaps, SystemPowerCaps};
use crate::cpu::CpuFreq;
use crate::macos::{PmSet, PowerMode};

/// Why GPUs on macOS cannot be controlled.
const MACOS_READ_ONLY: &str = "macOS exposes no GPU power or clock control";

/// One GPU's place: which backend, and its index there.
#[derive(Clone, Copy)]
enum Slot {
    Nvidia(u32),
    Amd(u32),
    Intel(u32),
    Tpu(u32),
    /// Intel Mac GPUs: backend position in `mac`, index within it.
    Mac(usize, u32),
    Apple(u32),
}

pub struct SystemControl {
    cpu: CpuFreq,
    nvidia: Option<NvidiaBackend>,
    amd: Option<AmdBackend>,
    intel: Option<IntelBackend>,
    apple: Option<AppleBackend>,
    mac: Vec<MacGpuBackend>,
    /// The macOS power mode; `None` off macOS (unless `PLOWS_PMSET` is set).
    pmset: Option<PmSet>,
    /// TPU chips, read-only. Identities only: no live sampler is started.
    tpus: Vec<GpuDevice>,
    /// Cross-vendor index → slot, in `plows-ctl list` order (the order
    /// `GpuManager` discovers backends in).
    slots: Vec<Slot>,
}

impl SystemControl {
    /// Load every vendor backend that is present. A missing one is not an
    /// error: a CPU-only node simply has no GPUs.
    pub fn load() -> Self {
        let nvidia = NvidiaBackend::try_load().ok();
        let amd = AmdBackend::try_load().ok();
        let intel = IntelBackend::try_load().ok();
        let apple = AppleBackend::try_load().ok();
        let mac: Vec<MacGpuBackend> = [Vendor::Amd, Vendor::Intel]
            .into_iter()
            .filter_map(|v| MacGpuBackend::try_load(v).ok())
            .collect();
        let pmset = (cfg!(target_os = "macos")
            || std::env::var_os(crate::macos::PMSET_ENV).is_some())
        .then(PmSet::system);
        let tpus = TpuBackend::discover_devices().unwrap_or_default();
        let mut slots = Vec::new();
        if let Some(b) = &nvidia {
            slots.extend((0..b.device_count() as u32).map(Slot::Nvidia));
        }
        if let Some(b) = &amd {
            slots.extend((0..b.device_count() as u32).map(Slot::Amd));
        }
        if let Some(b) = &intel {
            slots.extend((0..b.device_count() as u32).map(Slot::Intel));
        }
        slots.extend((0..tpus.len() as u32).map(Slot::Tpu));
        for (b, backend) in mac.iter().enumerate() {
            slots.extend((0..backend.device_count() as u32).map(|i| Slot::Mac(b, i)));
        }
        if let Some(b) = &apple {
            slots.extend((0..b.device_count() as u32).map(Slot::Apple));
        }
        Self {
            cpu: CpuFreq::system(),
            nvidia,
            amd,
            intel,
            apple,
            mac,
            pmset,
            tpus,
            slots,
        }
    }

    fn system_power(&self) -> Option<SystemPowerCaps> {
        let pmset = self.pmset.as_ref()?;
        let mut caps = SystemPowerCaps {
            mechanism: "pmset".into(),
            ..Default::default()
        };
        match pmset.read() {
            Ok(Some(state)) => {
                caps.power_mode = state.current.map(|m| m.as_str().to_string());
                caps.power_modes = state
                    .supported
                    .iter()
                    .map(|m| m.as_str().to_string())
                    .collect();
                caps.settable = true;
            }
            Ok(None) => caps.error = Some("this Mac has no power mode setting".into()),
            Err(e) => caps.error = Some(e),
        }
        Some(caps)
    }

    fn limits(&self, slot: Slot) -> PowerLimits {
        match slot {
            Slot::Nvidia(i) => self.nvidia.as_ref().and_then(|b| b.power_limits(i).ok()),
            Slot::Amd(i) => self.amd.as_ref().and_then(|b| b.power_limits(i).ok()),
            Slot::Intel(_) | Slot::Tpu(_) | Slot::Mac(..) | Slot::Apple(_) => None,
        }
        .unwrap_or_default()
    }

    fn write_limit(&self, slot: Slot, mw: u64) -> Result<(), String> {
        match slot {
            Slot::Nvidia(i) => {
                let b = self.nvidia.as_ref().ok_or("NVML is not loaded")?;
                let mw = u32::try_from(mw).map_err(|_| "limit too large".to_string())?;
                b.set_power_limit(i, mw).map_err(|e| e.to_string())
            }
            Slot::Amd(i) => {
                let b = self.amd.as_ref().ok_or("no amdgpu devices")?;
                b.set_power_limit(i, mw).map_err(|e| e.to_string())
            }
            Slot::Intel(_) => Err("Intel GPUs are read-only (Level Zero)".into()),
            Slot::Tpu(_) => {
                Err("TPUs are read-only; power and clock control are unsupported".into())
            }
            Slot::Apple(_) => {
                Err("Apple Silicon is read-only; power and clock control are unsupported".into())
            }
            Slot::Mac(..) => Err(MACOS_READ_ONLY.into()),
        }
    }

    fn gpu(&mut self, index: u32, slot: Slot) -> GpuCaps {
        let limits = self.limits(slot);
        let settable = match slot {
            Slot::Nvidia(_) => self
                .nvidia
                .as_ref()
                .is_some_and(|b| b.supports_power_limit()),
            Slot::Amd(_) => self.amd.as_ref().is_some_and(|b| b.supports_power_limit()),
            _ => false,
        } && limits.current_mw.is_some()
            && limits.max_mw.is_some();
        let (vendor, vi, dev, driver, persistence, perf_levels, perf_level) = match slot {
            Slot::Nvidia(i) => {
                let b = self.nvidia.as_ref().unwrap();
                (
                    "nvidia",
                    i,
                    b.devices().into_iter().nth(i as usize),
                    b.driver_version(),
                    b.persistence_mode(i),
                    vec!["auto", "low", "high"],
                    None,
                )
            }
            Slot::Amd(i) => {
                let b = self.amd.as_ref().unwrap();
                let level = match b.perf_level(i) {
                    Some(0) => Some("auto"),
                    Some(1) => Some("low"),
                    Some(2) => Some("high"),
                    Some(3) => Some("manual"),
                    _ => None,
                };
                (
                    "amd",
                    i,
                    b.devices().into_iter().nth(i as usize),
                    b.driver_version(),
                    None,
                    vec!["auto", "low", "high", "manual"],
                    level,
                )
            }
            Slot::Intel(i) => {
                let b = self.intel.as_ref().unwrap();
                (
                    "intel",
                    i,
                    b.devices().into_iter().nth(i as usize),
                    b.driver_version(),
                    None,
                    vec![],
                    None,
                )
            }
            Slot::Tpu(i) => (
                "google",
                i,
                self.tpus.get(i as usize).cloned(),
                None,
                None,
                vec![],
                None,
            ),
            Slot::Apple(i) => {
                let b = self.apple.as_ref().unwrap();
                (
                    "apple",
                    i,
                    b.devices().into_iter().nth(i as usize),
                    b.driver_version(),
                    None,
                    vec![],
                    None,
                )
            }
            Slot::Mac(b, i) => {
                let b = &self.mac[b];
                (
                    b.vendor().as_str(),
                    i,
                    b.devices().into_iter().nth(i as usize),
                    b.driver_version(),
                    None,
                    vec![],
                    None,
                )
            }
        };
        let read_only = match slot {
            Slot::Apple(_) | Slot::Mac(..) => MACOS_READ_ONLY,
            _ => "power limit control unavailable (read-only probe)",
        };
        let dev = dev.unwrap_or_else(|| {
            plows_gpu::GpuDevice::new(
                plows_gpu::Vendor::Amd,
                vi as usize,
                String::new(),
                String::new(),
            )
        });
        GpuCaps {
            index,
            vendor: vendor.into(),
            vendor_index: vi,
            name: dev.model,
            uuid: dev.uuid,
            pci_bus_id: dev.pci_bus_id,
            vram_bytes: dev.memory_total,
            driver_version: driver,
            power_limit_mw: limits.into(),
            power_limit_settable: settable,
            power_limit_error: (!settable).then(|| read_only.into()),
            persistence_mode: persistence,
            perf_levels: perf_levels.into_iter().map(str::to_string).collect(),
            perf_level: perf_level.map(str::to_string),
        }
    }
}

impl PowerControl for SystemControl {
    fn read(&mut self) -> NodeCaps {
        let slots = self.slots.clone();
        let gpus = slots
            .iter()
            .enumerate()
            .map(|(i, s)| self.gpu(i as u32, *s))
            .collect();
        NodeCaps {
            cpu: self.cpu.read(),
            gpus,
            system: self.system_power(),
        }
    }

    fn set_cpu_governor(&mut self, governor: &str) -> Result<(), String> {
        self.cpu.set_governor(governor).map_err(|e| e.to_string())
    }

    fn set_cpu_max_freq_khz(&mut self, khz: u64) -> Result<(), String> {
        self.cpu.set_max_freq_khz(khz).map_err(|e| e.to_string())
    }

    fn set_cpu_epp(&mut self, epp: &str) -> Result<(), String> {
        self.cpu.set_epp(epp).map_err(|e| e.to_string())
    }

    fn set_system_power_mode(&mut self, mode: &str) -> Result<(), String> {
        let pmset = self
            .pmset
            .as_ref()
            .ok_or("no system power mode control on this OS")?;
        let mode = PowerMode::parse(mode).ok_or_else(|| format!("unknown power mode {mode}"))?;
        let state = pmset.read()?.ok_or("this Mac has no power mode setting")?;
        pmset.set(state.mechanism, mode)
    }

    fn set_gpu_power_limit_mw(&mut self, index: u32, mw: u64) -> Result<(), String> {
        let slot = *self
            .slots
            .get(index as usize)
            .ok_or_else(|| format!("no GPU {index}"))?;
        self.write_limit(slot, mw)
    }
}
