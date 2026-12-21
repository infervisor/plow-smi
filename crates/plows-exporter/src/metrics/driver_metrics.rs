//! Counters a GPU driver publishes itself (macOS `IOAccelerator` statistics):
//! engine utilization, shared memory in use, recoveries, core count.
//!
//! Shared (unified) memory is exported under its own names, never as
//! `gpu_memory_*`, which means dedicated memory.

use super::registry::REGISTRY;
use once_cell::sync::Lazy;
use plows_gpu::GpuDriverMetrics;
use prometheus::{GaugeVec, Opts};
use std::sync::Mutex;

const LABELS: &[&str] = &["gpu_index", "vendor", "hostname", "brand", "uuid"];

fn gauge(name: &str, help: &str) -> GaugeVec {
    let metric = GaugeVec::new(Opts::new(name, help), LABELS).expect("valid driver metric");
    REGISTRY
        .register(Box::new(metric.clone()))
        .expect("unique driver metric");
    metric
}

struct DriverGauges {
    renderer: GaugeVec,
    tiler: GaugeVec,
    shared_in_use: GaugeVec,
    shared_allocated: GaugeVec,
    recoveries: GaugeVec,
    cores: GaugeVec,
    residency: GaugeVec,
}

impl DriverGauges {
    fn new() -> Self {
        Self {
            renderer: gauge(
                "gpu_renderer_utilization_percent",
                "GPU renderer (fragment/compute) engine utilization reported by the driver (0-100)",
            ),
            tiler: gauge(
                "gpu_tiler_utilization_percent",
                "GPU tiler (vertex) engine utilization reported by the driver (0-100)",
            ),
            shared_in_use: gauge(
                "gpu_shared_memory_in_use_bytes",
                "Shared system memory the GPU driver has in use; not dedicated VRAM",
            ),
            shared_allocated: gauge(
                "gpu_shared_memory_allocated_bytes",
                "Shared system memory the GPU driver has allocated; not dedicated VRAM",
            ),
            recoveries: gauge(
                "gpu_recovery_count",
                "GPU recoveries (driver-initiated resets) since boot",
            ),
            cores: gauge("gpu_core_count", "GPU cores reported by the driver"),
            residency: gauge(
                "gpu_active_residency_percent",
                "GPU active residency from power-state counters (Apple IOReport, 0-100)",
            ),
        }
    }

    fn all(&self) -> [&GaugeVec; 7] {
        [
            &self.renderer,
            &self.tiler,
            &self.shared_in_use,
            &self.shared_allocated,
            &self.recoveries,
            &self.cores,
            &self.residency,
        ]
    }

    fn update(&self, labels: &[&str], d: Option<&GpuDriverMetrics>) {
        let values = d.map_or([None; 7], |d| {
            [
                d.renderer_utilization.map(f64::from),
                d.tiler_utilization.map(f64::from),
                d.shared_memory_in_use_bytes.map(|v| v as f64),
                d.shared_memory_allocated_bytes.map(|v| v as f64),
                d.recoveries.map(|v| v as f64),
                d.core_count.map(f64::from),
                d.active_residency.map(f64::from),
            ]
        });
        for (metric, value) in self.all().into_iter().zip(values) {
            match value.filter(|v| v.is_finite()) {
                Some(v) => metric.with_label_values(labels).set(v),
                None => {
                    let _ = metric.remove_label_values(labels);
                }
            }
        }
    }
}

static DRIVER_METRICS: Lazy<DriverGauges> = Lazy::new(DriverGauges::new);
static PREVIOUS: Mutex<Vec<[String; 5]>> = Mutex::new(Vec::new());

/// Publish driver counters; series for devices or values that disappeared are removed.
pub fn update_driver_metrics(snapshots: &[crate::collector::GpuSnapshot]) {
    let mut previous = PREVIOUS.lock().unwrap_or_else(|e| e.into_inner());
    let key = |s: &crate::collector::GpuSnapshot| {
        [
            s.index.to_string(),
            s.vendor.to_string(),
            s.hostname.clone(),
            s.brand.clone(),
            s.uuid.clone(),
        ]
    };
    let current: Vec<[String; 5]> = snapshots
        .iter()
        .filter(|s| s.driver.is_some())
        .map(key)
        .collect();
    for old in previous.iter().filter(|old| !current.contains(old)) {
        let labels: [&str; 5] = std::array::from_fn(|i| old[i].as_str());
        DRIVER_METRICS.update(&labels, None);
    }
    for snap in snapshots.iter().filter(|s| s.driver.is_some()) {
        let k = key(snap);
        let labels: [&str; 5] = std::array::from_fn(|i| k[i].as_str());
        DRIVER_METRICS.update(&labels, snap.driver.as_ref());
    }
    *previous = current;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value(name: &str) -> Option<f64> {
        REGISTRY
            .gather()
            .iter()
            .find(|f| f.name() == name)
            .map(|f| f.get_metric()[0].get_gauge().get_value())
    }

    #[test]
    fn shared_memory_is_exported_apart_from_vram_and_removed_when_gone() {
        let mut snap = crate::collector::GpuSnapshot::new(
            0,
            "apple",
            "host".into(),
            "Apple M4 Pro".into(),
            "apple-soc-0".into(),
        );
        snap.driver = Some(GpuDriverMetrics {
            shared_memory_in_use_bytes: Some(1 << 30),
            renderer_utilization: Some(12.5),
            core_count: Some(20),
            ..Default::default()
        });
        update_driver_metrics(&[snap.clone()]);
        assert_eq!(
            value("gpu_shared_memory_in_use_bytes"),
            Some((1u64 << 30) as f64)
        );
        assert_eq!(value("gpu_renderer_utilization_percent"), Some(12.5));
        assert_eq!(value("gpu_core_count"), Some(20.0));
        assert_eq!(value("gpu_tiler_utilization_percent"), None);

        snap.driver = Some(GpuDriverMetrics::default());
        update_driver_metrics(&[snap]);
        assert_eq!(value("gpu_shared_memory_in_use_bytes"), None);
        update_driver_metrics(&[]);
        assert_eq!(value("gpu_core_count"), None);
    }
}
