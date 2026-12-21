//! What a node can do — the `plows-ctl capabilities` contract.
//!
//! This is read by plower's node agent, so its shape is a contract:
//! `contract_version` is bumped on any change a consumer would notice.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::cpu::CpuCaps;
use crate::profile::{Profile, Resolution};

/// Version of the `capabilities` / `apply` JSON contract.
///
/// 3: optional `system` block (macOS power mode) in capabilities, settings
/// and the node read-back; absent elsewhere.
pub const CONTRACT_VERSION: u32 = 3;

/// A GPU's power limits in milliwatts. `None` means "not reported", never 0.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PowerLimitsMw {
    pub current: Option<u64>,
    pub default: Option<u64>,
    pub min: Option<u64>,
    pub max: Option<u64>,
}

impl From<plows_gpu::PowerLimits> for PowerLimitsMw {
    fn from(p: plows_gpu::PowerLimits) -> Self {
        Self {
            current: p.current_mw,
            default: p.default_mw,
            min: p.min_mw,
            max: p.max_mw,
        }
    }
}

/// One GPU, with its inventory facts as raw numbers.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GpuCaps {
    /// Index across all vendors, in the order `plows-ctl list` prints them.
    pub index: u32,
    pub vendor: String,
    /// Index within the vendor's own backend.
    pub vendor_index: u32,
    pub name: String,
    pub uuid: String,
    pub pci_bus_id: String,
    pub vram_bytes: Option<u64>,
    pub driver_version: Option<String>,
    pub power_limit_mw: PowerLimitsMw,
    /// The setter and limit queries are available. This read-only capability
    /// check does not prove write permission; apply reports driver errors.
    pub power_limit_settable: bool,
    /// Why a write of the current limit was refused, when it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub power_limit_error: Option<String>,
    /// NVIDIA only; `None` where the vendor has no such mode.
    pub persistence_mode: Option<bool>,
    /// Performance levels this vendor's control accepts.
    pub perf_levels: Vec<String>,
    pub perf_level: Option<String>,
}

/// A system-wide power mode (macOS `pmset`): the control macOS offers in
/// place of CPU frequency and GPU power limits.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemPowerCaps {
    /// How it is set (`pmset`).
    pub mechanism: String,
    /// `automatic`, `low` or `high`; `None` when it could not be read.
    pub power_mode: Option<String>,
    /// Modes this machine accepts.
    pub power_modes: Vec<String>,
    /// The mode can be written. Writing still needs root; apply reports errors.
    pub settable: bool,
    /// Why the mode could not be read, when it could not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// The hardware facts profiles are resolved against.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct NodeCaps {
    pub cpu: Option<CpuCaps>,
    pub gpus: Vec<GpuCaps>,
    /// macOS only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<SystemPowerCaps>,
}

/// `plows-ctl capabilities --format json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Capabilities {
    pub contract_version: u32,
    pub plows_ctl_version: String,
    pub cpu: Option<CpuCaps>,
    pub gpus: Vec<GpuCaps>,
    /// System power mode (macOS only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<SystemPowerCaps>,
    /// What each profile would set on *this* node, and what it cannot.
    pub profiles: BTreeMap<String, Resolution>,
}

impl Capabilities {
    pub fn from_node(node: NodeCaps) -> Self {
        let profiles = Profile::ALL
            .iter()
            .map(|p| (p.as_str().to_string(), crate::profile::resolve(*p, &node)))
            .collect();
        Self {
            contract_version: CONTRACT_VERSION,
            plows_ctl_version: env!("CARGO_PKG_VERSION").to_string(),
            cpu: node.cpu,
            gpus: node.gpus,
            system: node.system,
            profiles,
        }
    }
}
