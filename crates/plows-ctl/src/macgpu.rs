//! GPUs on Intel Macs (Intel, AMD, external), read from the macOS driver
//! statistics. Read-only: macOS exposes no GPU power or clock control.

use anyhow::{bail, Result};
use colored::Colorize;
use plows_gpu::{GpuBackend, MacGpuBackend, Vendor};

use crate::{format_bytes, value_or_na, GpuListEntry, OutputFormat, NOT_AVAILABLE};

/// The error every GPU write command gives on macOS.
pub const READ_ONLY: &str = "macOS exposes no GPU power, clock or performance-level control. \
     The system power mode is the macOS control: `plows-ctl macos power-mode set low|automatic|high`";

fn load(vendor: Vendor) -> Result<MacGpuBackend> {
    let mut b = MacGpuBackend::try_load(vendor)
        .map_err(|e| anyhow::anyhow!("No {vendor} GPU found in the macOS driver registry: {e}"))?;
    // Per-process GPU time needs two samples; telemetry needs one.
    b.wait_ready(std::time::Duration::from_millis(1500));
    Ok(b)
}

pub fn list_gpus(vendor: Vendor, format: &OutputFormat) -> Result<()> {
    let backend = load(vendor)?;
    let entries: Vec<GpuListEntry> = backend
        .devices()
        .into_iter()
        .enumerate()
        .map(|(i, d)| {
            let m = backend.snapshot(i).unwrap_or_default();
            GpuListEntry {
                index: i as u32,
                name: d.model,
                uuid: d.uuid,
                temperature_c: m.temperature.map(|t| t as i64),
                power_w: m.power_usage.map(|w| w as u64),
                power_limit_w: None,
                memory_used: m
                    .memory_used
                    .map(format_bytes)
                    .unwrap_or_else(|| NOT_AVAILABLE.into()),
                memory_total: m
                    .memory_total
                    .map(format_bytes)
                    .unwrap_or_else(|| NOT_AVAILABLE.into()),
            }
        })
        .collect();
    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&entries)?),
        OutputFormat::Text => {
            println!(
                "{}",
                format!(
                    "{} GPUs detected (macOS driver, read-only): {}",
                    vendor,
                    entries.len()
                )
                .green()
            );
            for e in &entries {
                println!(
                    "{:>3} {:30} {:>6} {:>12} {:>16}",
                    e.index.to_string().cyan(),
                    e.name,
                    e.temperature_cell(),
                    e.power_cell(),
                    e.memory_cell()
                );
            }
        }
    }
    Ok(())
}

pub fn gpu_info(vendor: Vendor, index: u32, format: &OutputFormat) -> Result<()> {
    let backend = load(vendor)?;
    let Some(device) = backend.devices().into_iter().nth(index as usize) else {
        bail!(
            "{vendor} GPU {index} not found (detected {} devices)",
            backend.device_count()
        );
    };
    let m = backend.snapshot(index as usize).unwrap_or_default();
    let d = m.driver.clone().unwrap_or_default();
    let processes: Vec<_> = backend
        .collect_processes()
        .into_iter()
        .filter(|p| p.gpu_index == index)
        .map(|p| serde_json::json!({"pid": p.pid, "type": p.process_type, "gpu_percent": p.gpu_utilization}))
        .collect();
    let info = serde_json::json!({
        "index": index, "vendor": vendor.as_str(), "name": device.model, "uuid": device.uuid,
        "pci_bus_id": device.pci_bus_id, "driver_version": backend.driver_version(), "read_only": true,
        "utilization_percent": m.utilization, "memory_used_bytes": m.memory_used,
        "memory_total_bytes": m.memory_total, "shared_memory_in_use_bytes": d.shared_memory_in_use_bytes,
        "temperature_celsius": m.temperature, "power_watts": m.power_usage, "fan_percent": m.fan_speed,
        "clock_core_mhz": m.clock_graphics, "clock_memory_mhz": m.clock_memory,
        "processes": processes,
    });
    match format {
        OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&info)?),
        OutputFormat::Text => {
            println!(
                "{} {} (macOS driver, read-only)",
                vendor.as_str().to_uppercase(),
                device.model
            );
            println!(
                "  Driver:      macOS {}",
                value_or_na(backend.driver_version())
            );
            println!(
                "  Utilization: {}%",
                value_or_na(m.utilization.map(|u| format!("{u:.0}")))
            );
            println!(
                "  Memory:      {} / {}",
                m.memory_used
                    .map(format_bytes)
                    .unwrap_or_else(|| NOT_AVAILABLE.into()),
                m.memory_total
                    .map(format_bytes)
                    .unwrap_or_else(|| NOT_AVAILABLE.into())
            );
            if let Some(shared) = d.shared_memory_in_use_bytes {
                println!(
                    "  Shared mem:  {} in use (system memory)",
                    format_bytes(shared)
                );
            }
            println!(
                "  Temperature: {} °C",
                value_or_na(m.temperature.map(|t| format!("{t:.0}")))
            );
            println!(
                "  Power:       {} W",
                value_or_na(m.power_usage.map(|w| format!("{w:.1}")))
            );
            println!(
                "  Fan:         {}%",
                value_or_na(m.fan_speed.map(|f| format!("{f:.0}")))
            );
            println!("  Processes:   {}", processes.len());
        }
    }
    Ok(())
}
