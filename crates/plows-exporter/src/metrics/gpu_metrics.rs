//! GPU-specific Prometheus metrics (shared across AMD and NVIDIA).

use once_cell::sync::Lazy;
use prometheus::core::{Collector, Desc};
use prometheus::proto::MetricFamily;
use prometheus::{GaugeVec, IntGaugeVec, Opts};

use super::family::Family;
use super::registry::{publish, REGISTRY};
use super::soc_metrics::{self, SocChildren};
use std::sync::Mutex;

/// Labels applied to all GPU metrics.
const GPU_LABELS: &[&str] = &["gpu_index", "vendor", "hostname", "brand", "uuid"];

/// Helper to create and register an IntGaugeVec with standard GPU labels.
fn gpu_gauge(name: &str, help: &str) -> IntGaugeVec {
    let gauge = IntGaugeVec::new(Opts::new(name, help), GPU_LABELS)
        .unwrap_or_else(|e| panic!("Failed to create metric '{name}': {e}"));
    REGISTRY
        .register(Box::new(gauge.clone()))
        .unwrap_or_else(|e| panic!("Failed to register metric '{name}': {e}"));
    gauge
}

fn gpu_float_gauge(name: &str, help: &str) -> GaugeVec {
    let gauge = GaugeVec::new(Opts::new(name, help), GPU_LABELS).expect("valid GPU metric");
    REGISTRY
        .register(Box::new(gauge.clone()))
        .expect("unique GPU metric");
    gauge
}

/// All GPU-related Prometheus metrics.
pub struct GpuMetrics {
    pub gpu_utilization_percent: IntGaugeVec,
    pub memory_utilization_percent: IntGaugeVec,
    pub memory_total_bytes: IntGaugeVec,
    pub memory_used_bytes: IntGaugeVec,
    pub memory_free_bytes: IntGaugeVec,
    pub power_usage_watts: GaugeVec,
    pub power_limit_watts: GaugeVec,
    pub power_percent: GaugeVec,
    pub clock_core_mhz: IntGaugeVec,
    pub clock_memory_mhz: IntGaugeVec,
    pub temperature_celsius: IntGaugeVec,
    pub fan_speed: IntGaugeVec,
    /// 1 for the device's current telemetry state (`state` label: `live`,
    /// `idle`, `no lib`...), for backends that report one (TPUs).
    pub telemetry_state: IntGaugeVec,
}

/// Labels of `gpu_ecc_errors_total`: the GPU labels, then the memory
/// (`device`, `sram`) and the kind of error.
const ECC_LABELS: &[&str] = &[
    "gpu_index",
    "vendor",
    "hostname",
    "brand",
    "uuid",
    "memory",
    "type",
];

/// Memory error counts as counters carrying the driver's own totals, built
/// from the latest collection at scrape time (like the network counters), so
/// `rate()` and `increase()` work and a device that goes away stops appearing.
pub struct EccCounters {
    family: Family,
    latest: Mutex<Vec<([String; 7], u64)>>,
}

impl EccCounters {
    fn new() -> Self {
        Self {
            family: Family::counter(
                "gpu_ecc_errors_total",
                "Memory errors counted by the driver since it loaded, by memory and type",
                ECC_LABELS,
            ),
            latest: Mutex::new(Vec::new()),
        }
    }

    fn replace(&self, counts: Vec<([String; 7], u64)>) {
        *self.latest.lock().unwrap_or_else(|e| e.into_inner()) = counts;
    }
}

impl Collector for EccCounters {
    fn desc(&self) -> Vec<&Desc> {
        vec![self.family.desc()]
    }

    fn collect(&self) -> Vec<MetricFamily> {
        let latest = self.latest.lock().unwrap_or_else(|e| e.into_inner());
        let mut samples = self.family.samples();
        for (labels, count) in latest.iter() {
            let values: Vec<&str> = labels.iter().map(String::as_str).collect();
            samples.push(&values, *count as f64);
        }
        let mut out = Vec::new();
        samples.finish(&mut out);
        out
    }
}

/// Registered once; updated by [`update_gpu_metrics`].
struct SharedEcc(std::sync::Arc<EccCounters>);

impl Collector for SharedEcc {
    fn desc(&self) -> Vec<&Desc> {
        self.0.desc()
    }

    fn collect(&self) -> Vec<MetricFamily> {
        self.0.collect()
    }
}

static ECC_COUNTERS: Lazy<std::sync::Arc<EccCounters>> = Lazy::new(|| {
    let counters = std::sync::Arc::new(EccCounters::new());
    REGISTRY
        .register(Box::new(SharedEcc(std::sync::Arc::clone(&counters))))
        .expect("unique GPU metric");
    counters
});

impl GpuMetrics {
    fn new() -> Self {
        Self {
            gpu_utilization_percent: gpu_gauge(
                "gpu_utilization_percent",
                "GPU core utilization percentage (0-100)",
            ),
            memory_utilization_percent: gpu_gauge(
                "gpu_memory_utilization_percent",
                "GPU memory controller utilization percentage (0-100)",
            ),
            memory_total_bytes: gpu_gauge("gpu_memory_total_bytes", "Total GPU memory in bytes"),
            memory_used_bytes: gpu_gauge("gpu_memory_used_bytes", "Used GPU memory in bytes"),
            memory_free_bytes: gpu_gauge("gpu_memory_free_bytes", "Free GPU memory in bytes"),
            power_usage_watts: gpu_float_gauge(
                "gpu_power_usage_watts",
                "Current GPU power draw in watts",
            ),
            power_limit_watts: gpu_float_gauge("gpu_power_limit_watts", "GPU power limit in watts"),
            power_percent: gpu_float_gauge(
                "gpu_power_percent",
                "Average power draw as a percentage of the board's maximum, for drivers that \
                 publish no watts (AWS Neuron; refreshed about once a minute)",
            ),
            clock_core_mhz: gpu_gauge("gpu_clock_core_mhz", "GPU core/graphics clock speed in MHz"),
            clock_memory_mhz: gpu_gauge("gpu_clock_memory_mhz", "GPU memory clock speed in MHz"),
            temperature_celsius: gpu_gauge(
                "gpu_temperature_celsius",
                "GPU temperature in degrees Celsius",
            ),
            fan_speed: gpu_gauge(
                "gpu_fan_speed",
                "GPU fan speed (percentage for NVIDIA, RPM for AMD)",
            ),
            telemetry_state: {
                let labels: Vec<&str> = GPU_LABELS.iter().copied().chain(["state"]).collect();
                let gauge = IntGaugeVec::new(
                    Opts::new(
                        "gpu_telemetry_state",
                        "1 for the device's telemetry state (live, idle, no lib, error...): \
                         why live values are or are not present",
                    ),
                    &labels,
                )
                .expect("valid GPU metric");
                REGISTRY
                    .register(Box::new(gauge.clone()))
                    .expect("unique GPU metric");
                gauge
            },
        }
    }
}

/// Global GPU metrics instance.
pub static GPU_METRICS: Lazy<GpuMetrics> = Lazy::new(GpuMetrics::new);

/// Identity labels of a device seen in the previous collection.
struct DeviceKey {
    index: u32,
    vendor: &'static str,
    hostname: String,
    brand: String,
    uuid: String,
}

impl DeviceKey {
    fn matches(&self, snap: &crate::collector::GpuSnapshot) -> bool {
        self.index == snap.index
            && self.vendor == snap.vendor
            && self.hostname == snap.hostname
            && self.brand == snap.brand
            && self.uuid == snap.uuid
    }
}

struct PreviousDevice {
    key: DeviceKey,
    soc: Option<SocChildren>,
}

static PREVIOUS: Mutex<Vec<PreviousDevice>> = Mutex::new(Vec::new());

/// Update all GPU Prometheus gauges from a collection of snapshots.
pub fn update_gpu_metrics(snapshots: &[crate::collector::GpuSnapshot]) {
    let mut previous = PREVIOUS.lock().unwrap_or_else(|e| e.into_inner());
    let _publishing = publish();
    let integer_gauges = [
        &GPU_METRICS.gpu_utilization_percent,
        &GPU_METRICS.memory_utilization_percent,
        &GPU_METRICS.memory_total_bytes,
        &GPU_METRICS.memory_used_bytes,
        &GPU_METRICS.memory_free_bytes,
        &GPU_METRICS.clock_core_mhz,
        &GPU_METRICS.clock_memory_mhz,
        &GPU_METRICS.temperature_celsius,
        &GPU_METRICS.fan_speed,
    ];
    // Preserve registered children on normal updates; only remove missing devices/values.
    for old in previous.iter() {
        let current = snapshots.iter().find(|s| old.key.matches(s));
        if current.is_some() && old.soc.is_none() {
            continue;
        }
        let index = old.key.index.to_string();
        let labels = [
            index.as_str(),
            old.key.vendor,
            &old.key.hostname,
            &old.key.brand,
            &old.key.uuid,
        ];
        if current.is_none() {
            for gauge in &integer_gauges {
                let _ = gauge.remove_label_values(&labels);
            }
            let _ = GPU_METRICS.power_usage_watts.remove_label_values(&labels);
            let _ = GPU_METRICS.power_limit_watts.remove_label_values(&labels);
            let _ = GPU_METRICS.power_percent.remove_label_values(&labels);
        }
        if let Some(soc) = &old.soc {
            match current.and_then(|s| s.soc.as_ref()) {
                Some(new) => soc_metrics::prune_soc(&labels, soc, new),
                None => soc_metrics::remove_soc(&labels, soc),
            }
        }
    }
    previous.clear();
    // One series per device, for its current state only: rebuilt each time.
    GPU_METRICS.telemetry_state.reset();
    let mut ecc = Vec::new();
    for snap in snapshots {
        let index = snap.index.to_string();
        let labels = [
            index.as_str(),
            snap.vendor,
            &snap.hostname,
            &snap.brand,
            &snap.uuid,
        ];
        if let Some(state) = snap.state {
            GPU_METRICS
                .telemetry_state
                .with_label_values(&[labels[0], labels[1], labels[2], labels[3], labels[4], state])
                .set(1);
        }
        for e in &snap.ecc_errors {
            let names = [
                labels[0], labels[1], labels[2], labels[3], labels[4], e.memory, e.kind,
            ]
            .map(str::to_string);
            ecc.push((names, e.count));
        }
        if snap.vendor == "apple" {
            if let Some(soc) = &snap.soc {
                soc_metrics::update_soc(&labels, soc);
            }
        }
        let values = [
            snap.gpu_utilization_percent,
            snap.memory_utilization_percent,
            snap.memory_total_bytes.and_then(|v| i64::try_from(v).ok()),
            snap.memory_used_bytes.and_then(|v| i64::try_from(v).ok()),
            snap.memory_free_bytes.and_then(|v| i64::try_from(v).ok()),
            snap.clock_core_mhz.map(i64::from),
            snap.clock_memory_mhz.map(i64::from),
            snap.temperature_celsius,
            snap.fan_speed.map(i64::from),
        ];
        for (gauge, value) in integer_gauges.iter().zip(values) {
            if let Some(value) = value {
                gauge.with_label_values(&labels).set(value);
            } else {
                let _ = gauge.remove_label_values(&labels);
            }
        }
        for (gauge, value) in [
            (
                &GPU_METRICS.power_usage_watts,
                snap.power_usage_mw.map(|mw| mw as f64 / 1000.0),
            ),
            (
                &GPU_METRICS.power_limit_watts,
                snap.power_limit_mw.map(|mw| mw as f64 / 1000.0),
            ),
            (
                &GPU_METRICS.power_percent,
                snap.power_percent.map(f64::from),
            ),
        ] {
            if let Some(value) = value {
                gauge.with_label_values(&labels).set(value);
            } else {
                let _ = gauge.remove_label_values(&labels);
            }
        }
        previous.push(PreviousDevice {
            key: DeviceKey {
                index: snap.index,
                vendor: snap.vendor,
                hostname: snap.hostname.clone(),
                brand: snap.brand.clone(),
                uuid: snap.uuid.clone(),
            },
            soc: (snap.vendor == "apple")
                .then_some(snap.soc.as_ref())
                .flatten()
                .map(SocChildren::of),
        });
    }
    ECC_COUNTERS.replace(ecc);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::family::render;

    #[test]
    fn ecc_counts_are_counters_with_the_drivers_totals() {
        let counters = EccCounters::new();
        let labels = |kind: &str| {
            [
                "0",
                "aws",
                "host",
                "AWS Trainium2",
                "NEURON-SN0",
                "device",
                kind,
            ]
            .map(str::to_string)
        };
        counters.replace(vec![(labels("uncorrected"), 2), (labels("corrected"), 7)]);
        let text = render(counters);
        assert!(text.contains("# TYPE gpu_ecc_errors_total counter"));
        assert!(text.contains(
            "gpu_ecc_errors_total{gpu_index=\"0\",vendor=\"aws\",hostname=\"host\",\
             brand=\"AWS Trainium2\",uuid=\"NEURON-SN0\",memory=\"device\",type=\"uncorrected\"} 2"
        ));
        assert!(text.contains("type=\"corrected\""));

        // A device that goes away stops appearing.
        let empty = EccCounters::new();
        empty.replace(Vec::new());
        assert!(!render(empty).contains("gpu_ecc_errors_total"));
    }
}
