//! Optional SoC metrics, independent of dedicated GPU memory and vendor SDKs.

use super::registry::REGISTRY;
use once_cell::sync::Lazy;
use plows_gpu::{EngineMetrics, SocMetrics};
use prometheus::{GaugeVec, Opts};

const LABELS: &[&str] = &["gpu_index", "vendor", "hostname", "brand", "uuid"];

fn gauge(name: &str, help: &str, extra: &[&str]) -> GaugeVec {
    let labels: Vec<_> = LABELS.iter().chain(extra).copied().collect();
    let metric = GaugeVec::new(Opts::new(name, help), &labels).expect("valid SoC metric");
    REGISTRY
        .register(Box::new(metric.clone()))
        .expect("unique SoC metric");
    metric
}

struct EngineGauges {
    utilization: GaugeVec,
    power: GaugeVec,
    clock: GaugeVec,
    temperature: GaugeVec,
    cores: GaugeVec,
}
impl EngineGauges {
    fn new(prefix: &str, labels: &[&str]) -> Self {
        Self {
            utilization: gauge(
                &format!("{prefix}_utilization_percent"),
                "Engine active residency over the sample window (0-100); absent when unsupported",
                labels,
            ),
            power: gauge(
                &format!("{prefix}_power_watts"),
                "Average engine power over the sample window in watts",
                labels,
            ),
            clock: gauge(
                &format!("{prefix}_clock_mhz"),
                "Engine active-weighted clock frequency in MHz",
                labels,
            ),
            temperature: gauge(
                &format!("{prefix}_temperature_celsius"),
                "Average engine sensor temperature in Celsius",
                labels,
            ),
            cores: gauge(
                &format!("{prefix}_cores_total"),
                "Physical engine core count",
                labels,
            ),
        }
    }
    fn remove(&self, labels: &[&str]) {
        for metric in [
            &self.utilization,
            &self.power,
            &self.clock,
            &self.temperature,
            &self.cores,
        ] {
            let _ = metric.remove_label_values(labels);
        }
    }
    fn update(&self, labels: &[&str], engine: &EngineMetrics) {
        for (metric, value) in [
            (&self.utilization, engine.utilization.map(f64::from)),
            (&self.power, engine.power_watts.map(f64::from)),
            (&self.clock, engine.clock_mhz.map(f64::from)),
            (&self.temperature, engine.temperature_celsius.map(f64::from)),
            (&self.cores, engine.cores.map(f64::from)),
        ] {
            if let Some(value) = value.filter(|v| v.is_finite()) {
                metric.with_label_values(labels).set(value);
            } else {
                let _ = metric.remove_label_values(labels);
            }
        }
    }
}

struct SocGauges {
    cpu: EngineGauges,
    npu: EngineGauges,
    clusters: EngineGauges,
    memory_used: GaugeVec,
    memory_total: GaugeVec,
    compute_power: GaugeVec,
    system_power: GaugeVec,
    temperatures: GaugeVec,
}
impl SocGauges {
    fn new() -> Self {
        Self {
            cpu: EngineGauges::new("apple_cpu", &[]),
            npu: EngineGauges::new("apple_npu", &[]),
            clusters: EngineGauges::new("apple_cpu_cluster", &["cluster"]),
            memory_used: gauge(
                "apple_unified_memory_used_bytes",
                "System-wide used unified memory, not GPU allocations",
                &[],
            ),
            memory_total: gauge(
                "apple_unified_memory_total_bytes",
                "Installed unified physical memory shared by all SoC engines",
                &[],
            ),
            compute_power: gauge(
                "apple_compute_power_watts",
                "Sum of CPU, GPU and Neural Engine power; not whole-system power",
                &[],
            ),
            system_power: gauge(
                "apple_system_power_watts",
                "Whole-system power reported by SMC PSTR when available",
                &[],
            ),
            temperatures: gauge(
                "apple_temperature_celsius",
                "Named SMC or IOHID temperature sensors",
                &["sensor"],
            ),
        }
    }
    fn remove(&self, labels: &[&str], old: &SocChildren) {
        self.cpu.remove(labels);
        self.npu.remove(labels);
        for metric in [
            &self.memory_used,
            &self.memory_total,
            &self.compute_power,
            &self.system_power,
        ] {
            let _ = metric.remove_label_values(labels);
        }
        self.remove_children(labels, old, None);
    }
    fn remove_children(&self, labels: &[&str], old: &SocChildren, new: Option<&SocMetrics>) {
        for cluster in &old.clusters {
            if new.is_none_or(|s| !s.cpu_clusters.iter().any(|c| c.name == *cluster)) {
                let labels = [
                    labels[0], labels[1], labels[2], labels[3], labels[4], cluster,
                ];
                self.clusters.remove(&labels);
            }
        }
        for sensor in &old.temperatures {
            if new.is_none_or(|s| {
                !s.temperatures
                    .iter()
                    .any(|t| t.name == *sensor && t.celsius.is_finite())
            }) {
                let labels = [
                    labels[0], labels[1], labels[2], labels[3], labels[4], sensor,
                ];
                let _ = self.temperatures.remove_label_values(&labels);
            }
        }
    }
    fn update(&self, labels: &[&str], soc: &SocMetrics) {
        self.cpu.update(labels, &soc.cpu);
        self.npu.update(labels, &soc.npu);
        for cluster in &soc.cpu_clusters {
            let labels = [
                labels[0],
                labels[1],
                labels[2],
                labels[3],
                labels[4],
                &cluster.name,
            ];
            self.clusters.update(&labels, &cluster.metrics);
        }
        for (metric, value) in [
            (&self.memory_used, soc.memory_used_bytes.map(|v| v as f64)),
            (&self.memory_total, soc.memory_total_bytes.map(|v| v as f64)),
            (&self.compute_power, soc.compute_power_watts.map(f64::from)),
            (&self.system_power, soc.system_power_watts.map(f64::from)),
        ] {
            if let Some(value) = value.filter(|v| v.is_finite()) {
                metric.with_label_values(labels).set(value);
            } else {
                let _ = metric.remove_label_values(labels);
            }
        }
        for sensor in &soc.temperatures {
            if sensor.celsius.is_finite() {
                let labels = [
                    labels[0],
                    labels[1],
                    labels[2],
                    labels[3],
                    labels[4],
                    &sensor.name,
                ];
                self.temperatures
                    .with_label_values(&labels)
                    .set(sensor.celsius as f64);
            }
        }
    }
}
static SOC_METRICS: Lazy<SocGauges> = Lazy::new(SocGauges::new);

/// Names of a device's SoC child series, kept to remove ones that disappear.
#[derive(Default)]
pub(super) struct SocChildren {
    clusters: Vec<String>,
    temperatures: Vec<String>,
}
impl SocChildren {
    pub(super) fn of(soc: &SocMetrics) -> Self {
        Self {
            clusters: soc.cpu_clusters.iter().map(|c| c.name.clone()).collect(),
            temperatures: soc.temperatures.iter().map(|t| t.name.clone()).collect(),
        }
    }
}

pub(super) fn update_soc(labels: &[&str], soc: &SocMetrics) {
    SOC_METRICS.update(labels, soc);
}

pub(super) fn prune_soc(labels: &[&str], old: &SocChildren, new: &SocMetrics) {
    SOC_METRICS.remove_children(labels, old, Some(new));
}

pub(super) fn remove_soc(labels: &[&str], old: &SocChildren) {
    SOC_METRICS.remove(labels, old);
}

#[cfg(test)]
mod tests {
    use super::*;
    use plows_gpu::{CpuClusterMetrics, TemperatureSensor};

    fn label<'a>(family: &'a prometheus::proto::MetricFamily, name: &str) -> Vec<&'a str> {
        family
            .get_metric()
            .iter()
            .map(|m| {
                m.get_label()
                    .iter()
                    .find(|l| l.name() == name)
                    .unwrap()
                    .value()
            })
            .collect()
    }

    fn snapshot() -> crate::collector::GpuSnapshot {
        crate::collector::GpuSnapshot::new(
            0,
            "apple",
            "test".into(),
            "Apple test".into(),
            "test-soc".into(),
        )
    }

    #[test]
    fn optional_metrics_preserve_fractional_values_and_remove_stale_series() {
        let mut snap = snapshot();
        snap.gpu_utilization_percent = Some(42);
        snap.soc = Some(SocMetrics {
            npu: EngineMetrics {
                power_watts: Some(0.125),
                ..Default::default()
            },
            cpu_clusters: vec![
                CpuClusterMetrics {
                    name: "Efficiency".into(),
                    metrics: EngineMetrics {
                        cores: Some(4),
                        ..Default::default()
                    },
                },
                CpuClusterMetrics {
                    name: "Performance".into(),
                    metrics: EngineMetrics {
                        cores: Some(8),
                        ..Default::default()
                    },
                },
            ],
            temperatures: vec![
                TemperatureSensor {
                    name: "cpu".into(),
                    celsius: 50.0,
                },
                TemperatureSensor {
                    name: "gpu".into(),
                    celsius: 40.0,
                },
            ],
            ..Default::default()
        });
        crate::metrics::gpu_metrics::update_gpu_metrics(&[snap]);
        let families = REGISTRY.gather();
        let family = |name: &str| families.iter().find(|f| f.name() == name).unwrap();
        let npu = family("apple_npu_power_watts");
        assert_eq!(npu.get_metric()[0].get_gauge().get_value(), 0.125);
        assert!(!families
            .iter()
            .any(|f| f.name() == "apple_npu_utilization_percent"));
        assert_eq!(
            label(family("apple_cpu_cluster_cores_total"), "cluster"),
            ["Efficiency", "Performance"]
        );
        assert_eq!(
            label(family("apple_temperature_celsius"), "sensor"),
            ["cpu", "gpu"]
        );
        // Missing fields on a still-present device must remove the previous value.
        let mut missing = snapshot();
        missing.soc = Some(SocMetrics {
            cpu_clusters: vec![CpuClusterMetrics {
                name: "Performance".into(),
                metrics: EngineMetrics {
                    cores: Some(8),
                    ..Default::default()
                },
            }],
            temperatures: vec![TemperatureSensor {
                name: "cpu".into(),
                celsius: 50.0,
            }],
            ..Default::default()
        });
        crate::metrics::gpu_metrics::update_gpu_metrics(&[missing]);
        let families = REGISTRY.gather();
        let family = |name: &str| families.iter().find(|f| f.name() == name).unwrap();
        assert!(!families.iter().any(|f| f.name() == "apple_npu_power_watts"));
        assert_eq!(
            label(family("apple_cpu_cluster_cores_total"), "cluster"),
            ["Performance"]
        );
        assert_eq!(
            label(family("apple_temperature_celsius"), "sensor"),
            ["cpu"]
        );
        // Removing the whole device drops its base GPU and remaining SoC series.
        crate::metrics::gpu_metrics::update_gpu_metrics(&[]);
        let families = REGISTRY.gather();
        for name in [
            "apple_npu_power_watts",
            "apple_cpu_cluster_cores_total",
            "apple_temperature_celsius",
            "gpu_utilization_percent",
        ] {
            assert!(!families.iter().any(|f| f.name() == name), "{name}");
        }
    }
}
