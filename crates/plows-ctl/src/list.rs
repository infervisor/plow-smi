//! Cross-vendor list via `GpuManager` (NVIDIA + AMD + Intel).

use anyhow::Result;
use colored::Colorize;
use plows_gpu::GpuManager;

use crate::{format_bytes, GpuListEntry, OutputFormat, NOT_AVAILABLE};

/// List every GPU discovered by `plows-gpu`.
pub fn list_all(format: &OutputFormat) -> Result<()> {
    let mut mgr = GpuManager::discover();
    if !mgr.has_gpu() {
        anyhow::bail!(
            "No GPUs, TPUs or Neuron devices discovered (no NVML, amdgpu driver, Level Zero, TPU or neuron driver)"
        );
    }
    // One reading, so give background samplers (TPU) time for a first one.
    mgr.wait_ready(std::time::Duration::from_secs(15));
    mgr.refresh_all();

    let mut entries = Vec::new();
    let mut notices: Vec<(u32, String)> = Vec::new();
    let mut global = 0u32;
    for backend in mgr.backends() {
        let vendor = backend.vendor().as_str();
        for (id, device) in backend.devices().into_iter().enumerate() {
            let m = backend.snapshot(id).unwrap_or_default();
            if let Some(notice) = backend.telemetry_notice(id) {
                notices.push((global, notice));
            }
            entries.push((
                vendor,
                m.utilization.map(|u| u as i64),
                GpuListEntry {
                    index: global,
                    name: device.model,
                    uuid: device.uuid,
                    temperature_c: m.temperature.map(|t| t as i64),
                    power_w: m.power_usage.map(|w| w as u64),
                    power_limit_w: m.power_limit.map(|w| w as u64),
                    memory_used: m
                        .memory_used
                        .map(format_bytes)
                        .unwrap_or_else(|| NOT_AVAILABLE.into()),
                    memory_total: m
                        .memory_total
                        .map(format_bytes)
                        .unwrap_or_else(|| NOT_AVAILABLE.into()),
                },
            ));
            global += 1;
        }
    }

    match format {
        OutputFormat::Json => {
            let json: Vec<_> = entries
                .iter()
                .map(|(vendor, utilization, e)| {
                    let notice = notices
                        .iter()
                        .find(|(i, _)| *i == e.index)
                        .map(|(_, n)| n.as_str());
                    serde_json::json!({
                        "index": e.index,
                        "vendor": vendor,
                        "name": e.name,
                        "uuid": e.uuid,
                        "utilization_percent": utilization,
                        "temperature_c": e.temperature_c,
                        "power_w": e.power_w,
                        "power_limit_w": e.power_limit_w,
                        "memory_used": e.memory_used,
                        "memory_total": e.memory_total,
                        "notice": notice,
                    })
                })
                .collect();
            println!("{}", serde_json::to_string_pretty(&json)?);
        }
        OutputFormat::Text => {
            println!(
                "{}",
                format!("{} device(s) across all vendors", entries.len()).green()
            );
            println!("{}", "─".repeat(90));
            println!(
                "{:>3} {:8} {:28} {:>5} {:>6} {:>12} {:>16}",
                "ID".bold(),
                "Vendor".bold(),
                "Name".bold(),
                "Util".bold(),
                "Temp".bold(),
                "Power".bold(),
                "Memory".bold()
            );
            println!("{}", "─".repeat(90));
            for (vendor, utilization, e) in &entries {
                println!(
                    "{:>3} {:8} {:28} {:>5} {:>6} {:>12} {:>16}",
                    e.index.to_string().cyan(),
                    vendor,
                    e.name,
                    utilization.map_or_else(|| NOT_AVAILABLE.into(), |u| format!("{u}%")),
                    e.temperature_cell(),
                    e.power_cell(),
                    e.memory_cell(),
                );
            }
            for (ids, notice) in group_notices(&notices) {
                println!("{}", format!("  {ids}: ⚠ {notice}").yellow());
            }
        }
    }
    Ok(())
}

/// Notices with the devices that share them, in first-seen order, so eight
/// idle TPUs print one line (`0-7: ...`) instead of eight.
fn group_notices(notices: &[(u32, String)]) -> Vec<(String, &str)> {
    let mut groups: Vec<(&str, Vec<u32>)> = Vec::new();
    for (index, notice) in notices {
        match groups.iter_mut().find(|(n, _)| n == notice) {
            Some((_, ids)) => ids.push(*index),
            None => groups.push((notice, vec![*index])),
        }
    }
    groups
        .into_iter()
        .map(|(notice, ids)| (id_ranges(&ids), notice))
        .collect()
}

/// `[0, 1, 2, 5, 7, 8]` → `0-2,5,7-8`.
pub(crate) fn id_ranges(ids: &[u32]) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i < ids.len() {
        let start = ids[i];
        while i + 1 < ids.len() && ids[i + 1] == ids[i] + 1 {
            i += 1;
        }
        out.push(if ids[i] == start {
            start.to_string()
        } else {
            format!("{start}-{}", ids[i])
        });
        i += 1;
    }
    out.join(",")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_notices_share_one_line() {
        let idle = "idle: no workload".to_string();
        let notices: Vec<(u32, String)> = (0..8)
            .map(|i| (i, idle.clone()))
            .chain([(8, "other".to_string())])
            .collect();
        assert_eq!(
            group_notices(&notices),
            [
                ("0-7".to_string(), idle.as_str()),
                ("8".to_string(), "other")
            ]
        );
        assert_eq!(id_ranges(&[0, 1, 2, 5, 7, 8]), "0-2,5,7-8");
        assert_eq!(id_ranges(&[]), "");
    }
}
