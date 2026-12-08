//! Google Cloud TPU backend: chips from PCI sysfs, live metrics from libtpu.
//!
//! Discovery, identity, generation and process ownership need no library
//! ([`crate::tpu`]). Live metrics come from the libtpu monitoring SDK
//! ([`crate::ffi::libtpu`]), which reads what a running workload's libtpu
//! publishes. With no workload there is nothing to read, so the backend lists
//! the chips with their specified HBM and leaves live values absent.
//!
//! libtpu is large (hundreds of MB) and initializes runtime state when
//! loaded, so a sampler thread owns it and [`GpuBackend::refresh`] only copies
//! the latest published sample. The thread loads the library only once some
//! process already holds a chip, and prefers the exact `libtpu.so` that
//! process mapped, so the SDK matches the runtime it talks to whatever version
//! or virtualenv the workload uses.

use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::device::{GpuDevice, Vendor};
use crate::error::{GpuError, Result};
use crate::metrics::GpuBackend;
use crate::process::GpuProcessInfo;
use crate::tpu::{self, Chip, Holder};

/// Environment variable naming the `libtpu.so` to load, as libtpu itself uses it.
pub const LIBTPU_PATH_ENV: &str = "TPU_LIBRARY_PATH";

/// How often the sampler reads metrics.
const INTERVAL: Duration = Duration::from_secs(1);
/// A sample older than this is no longer reported.
const STALE_AFTER: Duration = Duration::from_secs(10);
/// Wait before trying again after every candidate library failed.
const RETRY_LOAD_AFTER: Duration = Duration::from_secs(60);
/// Longest [`TpuBackend::try_load`] waits for the first sample, so one-shot
/// callers see live values. Immediate when no workload holds a chip.
const FIRST_SAMPLE_WAIT: Duration = Duration::from_secs(15);

/// libtpu runtime metric names.
const DUTY_CYCLE: &str = "duty_cycle_pct";
const HBM_USED: &str = "hbm_capacity_usage";
const HBM_TOTAL: &str = "hbm_capacity_total";

/// Live values for one chip. `None` when no workload reports them.
#[derive(Debug, Clone, Default, PartialEq)]
struct ChipSample {
    duty_cycle: Option<f32>,
    hbm_used: Option<u64>,
    hbm_total: Option<u64>,
}

#[derive(Debug, Clone, Default)]
struct Sample {
    chips: Vec<ChipSample>,
    libtpu_version: Option<String>,
}

type Published = Arc<Mutex<Option<(Instant, Arc<Sample>)>>>;

/// TPU backend for every chip on the host.
pub struct TpuBackend {
    root: PathBuf,
    chips: Vec<Chip>,
    identities: Vec<GpuDevice>,
    current: Arc<Sample>,
    latest: Published,
    _sampler: Option<Sampler>,
}

struct Sampler {
    stop: mpsc::Sender<()>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Sampler {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl TpuBackend {
    /// Enumerate TPU chips under the host root and start the metrics sampler.
    pub fn try_load() -> Result<Self> {
        Self::with_root(crate::amdgpu::host_root())
    }

    fn with_root(root: PathBuf) -> Result<Self> {
        let chips = tpu::discover(&root)?;
        let identities = chips.iter().enumerate().map(identity).collect();
        let latest: Published = Arc::new(Mutex::new(None));
        let sampler = start_sampler(root.clone(), chips.clone(), Arc::clone(&latest))?;
        let mut backend = Self {
            root,
            chips,
            identities,
            current: Arc::new(Sample::default()),
            latest,
            _sampler: sampler,
        };
        backend.refresh();
        Ok(backend)
    }

    /// Generation of chip `id`.
    pub fn generation(&self, id: usize) -> Option<tpu::Generation> {
        self.chips.get(id).map(|c| c.generation)
    }

    fn chip(&self, id: usize) -> Option<&ChipSample> {
        self.current.chips.get(id)
    }
}

fn identity((index, chip): (usize, &Chip)) -> GpuDevice {
    let mut d = GpuDevice::new(
        Vendor::Google,
        index,
        format!("TPU-{}", chip.pci_addr),
        chip.generation.model(),
    );
    d.pci_bus_id = chip.pci_addr.clone();
    d.architecture = chip.generation.name();
    d.memory_total = chip.generation.hbm_bytes();
    d
}

impl GpuBackend for TpuBackend {
    fn vendor(&self) -> Vendor {
        Vendor::Google
    }

    fn device_count(&self) -> usize {
        self.chips.len()
    }

    fn devices(&self) -> Vec<GpuDevice> {
        self.identities.clone()
    }

    fn refresh(&mut self) {
        let fresh = self.latest.lock().ok().and_then(|slot| {
            slot.as_ref()
                .filter(|(at, _)| at.elapsed() < STALE_AFTER)
                .map(|(_, s)| Arc::clone(s))
        });
        self.current = fresh.unwrap_or_default();
    }

    /// Duty cycle: the share of time the TensorCores were executing.
    fn utilization(&self, id: usize) -> Option<f32> {
        self.chip(id)?.duty_cycle
    }

    fn memory_used(&self, id: usize) -> Option<u64> {
        self.chip(id)?.hbm_used
    }

    /// HBM the runtime reports, else the generation's specified capacity.
    fn memory_total(&self, id: usize) -> Option<u64> {
        self.chip(id)
            .and_then(|c| c.hbm_total)
            .or_else(|| self.identities.get(id)?.memory_total)
    }

    fn temperature(&self, _id: usize) -> Option<f32> {
        None
    }

    fn power_usage(&self, _id: usize) -> Option<f32> {
        None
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

    /// libtpu release of the loaded monitoring library.
    fn driver_version(&self) -> Option<String> {
        self.current.libtpu_version.clone()
    }

    /// Processes holding a chip's device node open. Per-process HBM is not
    /// published, so memory is 0 (unknown).
    fn collect_processes(&self) -> Vec<GpuProcessInfo> {
        tpu::holders(&self.root, &self.chips)
            .into_iter()
            .flat_map(|h| {
                h.chips.into_iter().map(move |chip| GpuProcessInfo {
                    pid: h.pid,
                    gpu_index: chip as u32,
                    gpu_memory_bytes: 0,
                    process_type: "C".into(),
                })
            })
            .collect()
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn start_sampler(root: PathBuf, chips: Vec<Chip>, latest: Published) -> Result<Option<Sampler>> {
    let (stop, stopping) = mpsc::channel();
    let (first_tx, first) = mpsc::sync_channel(1);
    let thread = std::thread::Builder::new()
        .name("plows-tpu-sampler".into())
        .spawn(move || {
            let mut state = SamplerState::new(root, chips);
            loop {
                let started = Instant::now();
                let sample = state.sample();
                if let Ok(mut slot) = latest.lock() {
                    *slot = Some((Instant::now(), Arc::new(sample)));
                }
                let _ = first_tx.try_send(());
                let remaining = INTERVAL.saturating_sub(started.elapsed());
                if !matches!(
                    stopping.recv_timeout(remaining),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ) {
                    break;
                }
            }
        })
        .map_err(|e| GpuError::InitializationFailed(e.to_string()))?;
    let sampler = Sampler {
        stop,
        thread: Some(thread),
    };
    // A slow library load only delays live values; discovery still succeeds.
    let _ = first.recv_timeout(FIRST_SAMPLE_WAIT);
    Ok(Some(sampler))
}

/// libtpu can only be loaded by a glibc build (static musl cannot `dlopen`):
/// chips are still listed, without live metrics.
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn start_sampler(_: PathBuf, _: Vec<Chip>, _: Published) -> Result<Option<Sampler>> {
    Ok(None)
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
struct SamplerState {
    root: PathBuf,
    chips: Vec<Chip>,
    sdk: Option<crate::ffi::libtpu::LibtpuSdk>,
    /// Holders at the last failed load, and when to try again regardless.
    failed: Option<(Vec<Holder>, Instant)>,
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
impl SamplerState {
    fn new(root: PathBuf, chips: Vec<Chip>) -> Self {
        Self {
            root,
            chips,
            sdk: None,
            failed: None,
        }
    }

    fn sample(&mut self) -> Sample {
        let mut sample = Sample {
            chips: vec![ChipSample::default(); self.chips.len()],
            libtpu_version: None,
        };
        if self.sdk.is_none() {
            self.try_load();
        }
        let Some(sdk) = &self.sdk else {
            return sample;
        };
        sample.libtpu_version = sdk.version().map(str::to_string);

        let mut holders: Option<Vec<Holder>> = None;
        let n = self.chips.len();
        let mut read = |name: &str, combine: Combine| -> Vec<Option<f64>> {
            let values = match sdk.metric(name) {
                Ok(m) => m.values,
                Err(e) => {
                    tracing::trace!(metric = name, error = %e, "TPU metric unavailable");
                    return vec![None; n];
                }
            };
            let values: Vec<Option<f64>> = values.iter().map(|v| parse_value(v)).collect();
            // Only scan /proc when the values do not cover every chip.
            let held = if values.len().is_multiple_of(n.max(1)) {
                None
            } else {
                Some(
                    holders
                        .get_or_insert_with(|| tpu::holders(&self.root, &self.chips))
                        .as_slice(),
                )
            };
            per_chip(&values, n, held, combine)
        };
        let duty = read(DUTY_CYCLE, Combine::Mean);
        let used = read(HBM_USED, Combine::Sum);
        let total = read(HBM_TOTAL, Combine::Sum);
        for (i, chip) in sample.chips.iter_mut().enumerate() {
            chip.duty_cycle = duty[i].map(|v| v.min(100.0) as f32);
            chip.hbm_used = used[i].map(|v| v as u64);
            chip.hbm_total = total[i].map(|v| v as u64);
        }
        sample
    }

    /// Load libtpu once a workload holds a chip. Never the first to touch a
    /// TPU: with no holder, nothing is loaded.
    fn try_load(&mut self) {
        let holders = tpu::holders(&self.root, &self.chips);
        if holders.is_empty() {
            return;
        }
        if let Some((seen, at)) = &self.failed {
            if *seen == holders && at.elapsed() < RETRY_LOAD_AFTER {
                return;
            }
        }
        for path in candidates(&self.root, &holders) {
            match crate::ffi::libtpu::LibtpuSdk::load(&path) {
                Ok(sdk) => {
                    tracing::info!(
                        path = %sdk.path().display(),
                        version = sdk.version().unwrap_or("unknown"),
                        api = %sdk.api_version(),
                        "Loaded libtpu monitoring SDK"
                    );
                    self.sdk = Some(sdk);
                    self.failed = None;
                    return;
                }
                Err(e) => {
                    tracing::debug!(path = %path.display(), error = %e, "libtpu candidate failed")
                }
            }
        }
        tracing::info!("No usable libtpu found; TPU chips listed without live metrics");
        self.failed = Some((holders, Instant::now()));
    }
}

/// Libraries to try, best first: the explicit override, then the library each
/// workload mapped, then standard install locations.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn candidates(root: &Path, holders: &[Holder]) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    if let Some(p) = std::env::var_os(LIBTPU_PATH_ENV).filter(|p| !p.is_empty()) {
        out.push(PathBuf::from(p));
    }
    out.extend(
        holders
            .iter()
            .filter_map(|h| tpu::mapped_libtpu(root, h.pid)),
    );
    for dir in ["lib", "usr/lib", "usr/local/lib"] {
        out.push(root.join(dir).join("libtpu.so"));
    }
    for base in ["usr/local/lib", "usr/lib"] {
        let Ok(entries) = std::fs::read_dir(root.join(base)) else {
            continue;
        };
        let mut pythons: Vec<PathBuf> = entries
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_str()
                    .is_some_and(|n| n.starts_with("python3"))
            })
            .map(|e| e.path())
            .collect();
        pythons.sort();
        for py in pythons.into_iter().rev() {
            for pkgs in ["dist-packages", "site-packages"] {
                out.push(py.join(pkgs).join("libtpu/libtpu.so"));
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    out.retain(|p| p.is_file() && seen.insert(p.clone()));
    out
}

#[derive(Clone, Copy)]
enum Combine {
    /// Percentages per TensorCore average into the chip's.
    Mean,
    /// Bytes per TensorCore add up to the chip's.
    Sum,
}

/// Spread device-ordered values onto chips.
///
/// libtpu reports one value per chip, or per TensorCore on chips with two.
/// The values cover every chip, or, when a workload was given a subset
/// (`TPU_VISIBLE_CHIPS`), the chips it holds. With several holders the subset
/// is ambiguous, so nothing is attributed rather than guessed.
fn per_chip(
    values: &[Option<f64>],
    n_chips: usize,
    holders: Option<&[Holder]>,
    combine: Combine,
) -> Vec<Option<f64>> {
    let mut out = vec![None; n_chips];
    let all: Vec<usize> = (0..n_chips).collect();
    let targets: &[usize] = match holders {
        None => &all,
        Some([only]) => &only.chips,
        Some(_) => return out,
    };
    if values.is_empty() || targets.is_empty() || !values.len().is_multiple_of(targets.len()) {
        return out;
    }
    let per = values.len() / targets.len();
    for (group, &chip) in values.chunks(per).zip(targets) {
        let Some(group) = group.iter().copied().collect::<Option<Vec<f64>>>() else {
            continue;
        };
        let sum: f64 = group.iter().sum();
        if let Some(slot) = out.get_mut(chip) {
            *slot = Some(match combine {
                Combine::Mean => sum / group.len() as f64,
                Combine::Sum => sum,
            });
        }
    }
    out
}

/// Parse a metric value such as `"42.10"` or `"34359738368"`.
fn parse_value(raw: &str) -> Option<f64> {
    let v: f64 = raw.trim().trim_end_matches('%').trim().parse().ok()?;
    (v.is_finite() && v >= 0.0).then_some(v)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::amdgpu::tests::FakeHost;
    use crate::tpu::tests::{tpu, Node};

    fn vals(v: &[f64]) -> Vec<Option<f64>> {
        v.iter().map(|&x| Some(x)).collect()
    }

    #[test]
    fn values_map_onto_chips_per_chip_or_per_core() {
        assert_eq!(
            per_chip(&vals(&[10.0, 20.0]), 2, None, Combine::Mean),
            [Some(10.0), Some(20.0)]
        );
        // Two TensorCores per chip.
        assert_eq!(
            per_chip(&vals(&[10.0, 30.0, 0.0, 50.0]), 2, None, Combine::Mean),
            [Some(20.0), Some(25.0)]
        );
        assert_eq!(
            per_chip(&vals(&[1.0, 2.0, 3.0, 4.0]), 2, None, Combine::Sum),
            [Some(3.0), Some(7.0)]
        );
        // An unparsable value leaves only its chip empty.
        assert_eq!(
            per_chip(&[None, Some(5.0)], 2, None, Combine::Sum),
            [None, Some(5.0)]
        );
    }

    #[test]
    fn a_subset_maps_onto_the_only_holder_and_never_guesses() {
        let one = [Holder {
            pid: 9,
            chips: vec![1, 3],
        }];
        assert_eq!(
            per_chip(&vals(&[7.0, 8.0]), 4, Some(&one), Combine::Mean),
            [None, Some(7.0), None, Some(8.0)]
        );
        let two = [
            Holder {
                pid: 9,
                chips: vec![0],
            },
            Holder {
                pid: 10,
                chips: vec![1, 2],
            },
        ];
        assert_eq!(
            per_chip(&vals(&[7.0, 8.0]), 4, Some(&two), Combine::Mean),
            [None; 4]
        );
        assert_eq!(
            per_chip(&vals(&[1.0, 2.0, 3.0]), 2, None, Combine::Sum),
            [None; 2]
        );
        assert_eq!(per_chip(&[], 2, None, Combine::Sum), [None; 2]);
    }

    #[test]
    fn parses_metric_text() {
        assert_eq!(parse_value(" 42.5 "), Some(42.5));
        assert_eq!(parse_value("34359738368"), Some(34359738368.0));
        assert_eq!(parse_value("12%"), Some(12.0));
        assert_eq!(parse_value("NaN"), None);
        assert_eq!(parse_value("-1"), None);
        assert_eq!(parse_value("n/a"), None);
    }

    #[test]
    fn lists_chips_and_holders_without_a_workload_library() {
        let host = FakeHost::new("tpu-backend");
        tpu(&host, "0000:00:05.0", "0x006f", Node::Vfio(2));
        tpu(&host, "0000:00:06.0", "0x0063", Node::Vfio(3));
        host.symlink("proc/4242/fd/9", "/dev/vfio/3");

        let mut b = TpuBackend::with_root(host.root.clone()).unwrap();
        b.refresh();
        assert_eq!(b.vendor(), Vendor::Google);
        assert_eq!(b.device_count(), 2);
        let devs = b.devices();
        assert_eq!(devs[0].model, "Google TPU v6e (Trillium)");
        assert_eq!(devs[1].architecture, "v5e");
        assert_eq!(devs[1].pci_bus_id, "0000:00:06.0");
        assert_eq!(b.generation(1), Some(tpu::Generation::V5e));
        // Specified HBM until a workload reports its own; no fabricated usage.
        assert_eq!(b.memory_total(0), Some(32 << 30));
        assert_eq!(b.memory_used(0), None);
        assert_eq!(b.utilization(0), None);
        assert_eq!(b.snapshot(5), None);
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

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn candidates_prefer_the_override_then_the_workload_library() {
        let host = FakeHost::new("tpu-candidates");
        host.write("proc/77/root/venv/libtpu/libtpu.so", "elf");
        host.write(
            "proc/77/maps",
            "7f00-7f01 r-xp 00000000 08:01 42 /venv/libtpu/libtpu.so\n",
        );
        host.write(
            "usr/local/lib/python3.11/dist-packages/libtpu/libtpu.so",
            "elf",
        );
        host.write("usr/lib/libtpu.so", "elf");
        let got = candidates(
            &host.root,
            &[Holder {
                pid: 77,
                chips: vec![0],
            }],
        );
        let rel: Vec<_> = got
            .iter()
            .map(|p| {
                p.strip_prefix(&host.root)
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .to_string()
            })
            .collect();
        assert_eq!(
            rel,
            [
                "proc/77/root/venv/libtpu/libtpu.so",
                "usr/lib/libtpu.so",
                "usr/local/lib/python3.11/dist-packages/libtpu/libtpu.so",
            ]
        );
    }
}
