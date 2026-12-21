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

// The sampler, and what only it uses, is built where libtpu can be loaded
// (`start_sampler`'s target); elsewhere chips are listed without live values.
#![cfg_attr(
    not(all(
        target_os = "linux",
        target_env = "gnu",
        target_pointer_width = "64",
        target_endian = "little"
    )),
    allow(dead_code, unused_imports)
)]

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
/// A loaded SDK whose reads have failed this long while a chip is held is
/// replaced: the workload may have been restarted with another libtpu, or
/// the client lost its runtime. (The library itself stays mapped.)
const RELOAD_AFTER: Duration = Duration::from_secs(30);
/// Longest a dropped backend waits for its sampler to stop. A sampler stuck
/// in a slow library call is detached rather than holding up the caller's
/// exit (a terminal monitor restores the terminal only after this).
const SHUTDOWN_WAIT: Duration = Duration::from_secs(2);
/// Values per chip a metric may carry: one, or one per TensorCore on chips
/// with two (v2, v3, v4 and v5p).
const MAX_VALUES_PER_CHIP: usize = 2;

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

/// Why live values are, or are not, available on this host.
#[derive(Debug, Clone, Default, PartialEq)]
enum Status {
    /// No sample yet, or the last one is stale.
    #[default]
    Starting,
    /// No workload uses a chip. `uncertain` when that rests on a `/proc`
    /// scan that could not inspect every process.
    Idle { uncertain: bool },
    /// A workload holds a chip but no usable libtpu was found. `pids` is
    /// empty when the holder is not visible to this user.
    NoLibrary { pids: Vec<u32> },
    /// libtpu loaded but its runtime metrics could not be read.
    Unavailable(String),
    /// Metrics are being read.
    Live,
    /// The sampler has published before but not recently.
    Stale,
    /// This build cannot load libtpu.
    Unsupported,
}

#[derive(Debug, Clone, Default)]
struct Sample {
    chips: Vec<ChipSample>,
    /// Whether some process holds each chip.
    held: Vec<bool>,
    status: Status,
    libtpu_version: Option<String>,
    /// Holders from the same `/proc` scan, reused by process listing.
    holders: Vec<Holder>,
}

type Published = Arc<Mutex<Option<(Instant, Arc<Sample>)>>>;

/// TPU backend for every chip on the host.
pub struct TpuBackend {
    root: PathBuf,
    chips: Vec<Chip>,
    identities: Vec<GpuDevice>,
    current: Arc<Sample>,
    latest: Published,
    sampler: Option<Sampler>,
}

struct Sampler {
    stop: mpsc::Sender<()>,
    /// Disconnects when the thread exits. (A `Mutex` only to make the
    /// backend `Sync`; it is used from `drop` alone.)
    done: Mutex<mpsc::Receiver<()>>,
    /// Signalled after the first sample; taken by [`GpuBackend::wait_ready`].
    first: Option<Mutex<mpsc::Receiver<()>>>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Sampler {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        let stopped = self.done.get_mut().map_or(true, |done| {
            !matches!(
                done.recv_timeout(SHUTDOWN_WAIT),
                Err(mpsc::RecvTimeoutError::Timeout)
            )
        });
        match self.thread.take() {
            Some(thread) if stopped => {
                let _ = thread.join();
            }
            // Detached: it exits at its next stop check, or with the process.
            _ => tracing::debug!("TPU sampler still busy; not waiting for it"),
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
        let current = Sample {
            status: if sampler.is_some() {
                Status::Starting
            } else {
                Status::Unsupported
            },
            ..Sample::default()
        };
        let mut backend = Self {
            root,
            chips,
            identities,
            current: Arc::new(current),
            latest,
            sampler,
        };
        backend.refresh();
        Ok(backend)
    }

    /// Chips on this host as devices, without starting the metrics sampler
    /// (for callers that only need identities, such as capability reports).
    pub fn discover_devices() -> Result<Vec<GpuDevice>> {
        let chips = tpu::discover(&crate::amdgpu::host_root())?;
        Ok(chips.iter().enumerate().map(identity).collect())
    }

    /// Generation of chip `id`.
    pub fn generation(&self, id: usize) -> Option<tpu::Generation> {
        self.chips.get(id).map(|c| c.generation)
    }

    fn chip(&self, id: usize) -> Option<&ChipSample> {
        self.current.chips.get(id)
    }

    /// A one-word state for chip `id` and, when values are missing, why.
    fn chip_state(&self, id: usize) -> Option<(&'static str, Option<String>)> {
        if id >= self.chips.len() {
            return None;
        }
        let live = self
            .chip(id)
            .is_some_and(|c| c.duty_cycle.is_some() || c.hbm_used.is_some());
        if live {
            return Some(("live", None));
        }
        // Statuses about a workload describe the chips it holds; a chip no
        // process holds is simply idle, whatever happens on its neighbours.
        let unheld = self.current.held.get(id) == Some(&false);
        let (word, why) = match &self.current.status {
            Status::NoLibrary { .. } | Status::Unavailable(_) | Status::Live if unheld => (
                "idle",
                "idle: no workload is using this TPU; live metrics appear while one runs".into(),
            ),
            Status::Starting => ("wait", "waiting for the first TPU sample".into()),
            Status::Idle { uncertain: false } => (
                "idle",
                "idle: no workload is using this TPU; live metrics appear while one runs".into(),
            ),
            Status::Idle { uncertain: true } => (
                "idle?",
                "no visible workload holds this TPU \
                 (other users' processes need root to inspect)"
                    .into(),
            ),
            Status::NoLibrary { pids } if pids.is_empty() => (
                "no lib",
                format!(
                    "a workload holds the TPU but its process is not visible and no \
                     libtpu.so was found; set {LIBTPU_PATH_ENV} or run as root"
                ),
            ),
            Status::NoLibrary { pids } => (
                "no lib",
                format!(
                    "workload {} holds the TPU but no usable libtpu.so was found; \
                     set {LIBTPU_PATH_ENV}",
                    pid_list(pids)
                ),
            ),
            Status::Unavailable(e) => ("error", format!("libtpu runtime metrics unavailable: {e}")),
            Status::Live if self.current.held.get(id) == Some(&true) => (
                "held",
                "the workload's metrics cannot be attributed to this chip".into(),
            ),
            Status::Live => ("unused", "not used by the running workload".into()),
            Status::Stale => (
                "stale",
                format!(
                    "TPU metrics stopped updating (no sample for over {}s)",
                    STALE_AFTER.as_secs()
                ),
            ),
            Status::Unsupported => (
                "n/a",
                "this build cannot load libtpu (needs a 64-bit little-endian glibc build)".into(),
            ),
        };
        Some((word, Some(why)))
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
        let latest = self.latest.lock().ok().and_then(|slot| slot.clone());
        match latest {
            Some((at, sample)) if at.elapsed() < STALE_AFTER => self.current = sample,
            Some(_) => {
                self.current = Arc::new(Sample {
                    status: Status::Stale,
                    ..Sample::default()
                })
            }
            None if self.sampler.is_some() => self.current = Arc::new(Sample::default()),
            None => {}
        }
    }

    /// Wait for the sampler's first reading (a library load can take
    /// seconds), so one-shot callers see live values.
    fn wait_ready(&mut self, timeout: Duration) {
        if let Some(first) = self.sampler.as_mut().and_then(|s| s.first.take()) {
            if let Ok(first) = first.into_inner() {
                let _ = first.recv_timeout(timeout);
            }
        }
        self.refresh();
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

    fn telemetry_notice(&self, id: usize) -> Option<String> {
        self.chip_state(id)?.1
    }

    fn telemetry_state(&self, id: usize) -> Option<&'static str> {
        Some(self.chip_state(id)?.0)
    }

    /// Processes holding a chip's device node open. Per-process HBM is not
    /// published, so memory is 0 (unknown).
    fn collect_processes(&self) -> Vec<GpuProcessInfo> {
        let sampled = self.latest.lock().ok().and_then(|slot| {
            slot.as_ref()
                .filter(|(at, _)| at.elapsed() < STALE_AFTER)
                .map(|(_, sample)| sample.holders.clone())
        });
        // Without a sampler (other platforms) there is no sample to reuse.
        let holders = sampled.unwrap_or_else(|| {
            if self.sampler.is_none() {
                tpu::holders(&self.root, &self.chips)
            } else {
                Vec::new()
            }
        });
        holders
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

#[cfg(all(
    target_os = "linux",
    target_env = "gnu",
    target_pointer_width = "64",
    target_endian = "little"
))]
fn start_sampler(root: PathBuf, chips: Vec<Chip>, latest: Published) -> Result<Option<Sampler>> {
    let (stop, stopping) = mpsc::channel();
    let (first_tx, first) = mpsc::sync_channel(1);
    let (done_tx, done) = mpsc::channel::<()>();
    let thread = std::thread::Builder::new()
        .name("plows-tpu-sampler".into())
        .spawn(move || {
            let _done = done_tx;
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
    // Never wait here: a slow library load only delays live values.
    Ok(Some(Sampler {
        stop,
        done: Mutex::new(done),
        first: Some(Mutex::new(first)),
        thread: Some(thread),
    }))
}

/// libtpu can only be loaded by a glibc build (static musl cannot `dlopen`):
/// chips are still listed, without live metrics.
#[cfg(not(all(
    target_os = "linux",
    target_env = "gnu",
    target_pointer_width = "64",
    target_endian = "little"
)))]
fn start_sampler(_: PathBuf, _: Vec<Chip>, _: Published) -> Result<Option<Sampler>> {
    Ok(None)
}

#[cfg(all(
    target_os = "linux",
    target_env = "gnu",
    target_pointer_width = "64",
    target_endian = "little"
))]
struct SamplerState {
    root: PathBuf,
    chips: Vec<Chip>,
    sdk: Option<crate::ffi::libtpu::LibtpuSdk>,
    /// Holders at the last failed load, and when to try again regardless.
    failed: Option<(Vec<Holder>, Instant)>,
    /// Since when reads have failed with a chip held.
    unavailable_since: Option<Instant>,
}

#[cfg(all(
    target_os = "linux",
    target_env = "gnu",
    target_pointer_width = "64",
    target_endian = "little"
))]
impl SamplerState {
    fn new(root: PathBuf, chips: Vec<Chip>) -> Self {
        Self {
            root,
            chips,
            sdk: None,
            failed: None,
            unavailable_since: None,
        }
    }

    fn sample(&mut self) -> Sample {
        let n = self.chips.len();
        let in_use: Vec<Option<bool>> = self
            .chips
            .iter()
            .map(|c| tpu::in_use(&self.root, c))
            .collect();
        // Only chips sysfs cannot vouch for depend on the /proc scan.
        let scan = if in_use.iter().all(|state| *state == Some(false)) {
            tpu::HolderScan::default()
        } else {
            tpu::scan_holders(&self.root, &self.chips)
        };
        let mut sample = Sample {
            chips: vec![ChipSample::default(); n],
            held: (0..n)
                .map(|i| {
                    in_use[i] == Some(true) || scan.holders.iter().any(|h| h.chips.contains(&i))
                })
                .collect(),
            status: Status::Starting,
            libtpu_version: None,
            holders: scan.holders.clone(),
        };
        let uncertain = scan.unreadable > 0 && in_use.contains(&None);
        // An explicit library lets an unprivileged user read another user's
        // workload on chips sysfs cannot vouch for.
        let probing = !sample.held.contains(&true);
        if probing && !(uncertain && override_path().is_some()) {
            // Nothing to read until a workload starts; a loaded SDK stays loaded.
            sample.status = Status::Idle { uncertain };
            return sample;
        }
        if self.sdk.is_none() {
            self.try_load(&scan.holders);
        }
        let Some(sdk) = &self.sdk else {
            sample.status = if probing {
                // Only probing on the strength of TPU_LIBRARY_PATH: no
                // workload is known to hold a chip, so this is not a
                // missing library for one.
                Status::Idle { uncertain }
            } else {
                Status::NoLibrary {
                    pids: scan.holders.iter().map(|h| h.pid).collect(),
                }
            };
            return sample;
        };
        sample.libtpu_version = sdk.version().map(str::to_string);

        let targets = if probing {
            // Holders unknown: only values covering every chip are used.
            Some((0..n).collect())
        } else {
            metric_targets(&sample.held, &scan.holders)
        };
        let mut error = None;
        let mut read = |name: &str, combine: Combine| -> Vec<Option<f64>> {
            let values = match sdk.metric(name) {
                Ok(m) => m.values,
                Err(e) => {
                    tracing::trace!(metric = name, error = %e, "TPU metric unavailable");
                    error.get_or_insert_with(|| e.to_string());
                    return vec![None; n];
                }
            };
            let values: Vec<Option<f64>> = values.iter().map(|v| parse_value(v)).collect();
            // Probing, the holders are unknown, so only one value for every
            // chip on the host is unambiguous (per-core values for a subset
            // could divide evenly onto the wrong chips).
            if probing && values.len() != n {
                return vec![None; n];
            }
            per_chip(&values, n, targets.as_deref(), combine)
        };
        let duty = read(DUTY_CYCLE, Combine::Mean);
        let used = read(HBM_USED, Combine::Sum);
        let total = read(HBM_TOTAL, Combine::Sum);
        for (i, chip) in sample.chips.iter_mut().enumerate() {
            chip.duty_cycle = duty[i].map(|v| v.min(100.0) as f32);
            chip.hbm_used = used[i].map(|v| v as u64);
            chip.hbm_total = total[i].map(|v| v as u64);
        }
        let any = sample
            .chips
            .iter()
            .any(|c| c.duty_cycle.is_some() || c.hbm_used.is_some());
        sample.status = match error {
            _ if probing && !any => Status::Idle { uncertain },
            Some(e) if !any => Status::Unavailable(e),
            _ => Status::Live,
        };
        if matches!(sample.status, Status::Unavailable(_)) {
            let since = *self.unavailable_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= RELOAD_AFTER {
                tracing::info!(
                    "libtpu metrics unavailable for {RELOAD_AFTER:?}; reloading the SDK"
                );
                self.sdk = None;
                self.failed = None;
                self.unavailable_since = None;
            }
        } else {
            self.unavailable_since = None;
        }
        sample
    }

    /// Load libtpu once a workload holds a chip. Never the first to touch a
    /// TPU: with no holder, nothing is loaded. A holder this user cannot see
    /// (known only from sysfs) contributes no mapped library, so the override
    /// and standard locations are tried.
    fn try_load(&mut self, holders: &[Holder]) {
        if let Some((seen, at)) = &self.failed {
            if seen == holders && at.elapsed() < RETRY_LOAD_AFTER {
                return;
            }
        }
        let chosen = override_path();
        for path in candidates(&self.root, holders) {
            // Libraries found on disk or in another process's maps must be
            // owned by someone trusted; the explicit override is trusted.
            let check_owner = chosen.as_ref() != Some(&path);
            match crate::ffi::libtpu::LibtpuSdk::load(&path, check_owner) {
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
        self.failed = Some((holders.to_vec(), Instant::now()));
    }
}

/// Libraries to try, best first: the explicit override, then the library each
/// workload mapped, then standard install locations.
#[cfg(all(
    target_os = "linux",
    target_env = "gnu",
    target_pointer_width = "64",
    target_endian = "little"
))]
fn candidates(root: &Path, holders: &[Holder]) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    out.extend(override_path());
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

/// The library named by [`LIBTPU_PATH_ENV`], if set.
fn override_path() -> Option<PathBuf> {
    std::env::var_os(LIBTPU_PATH_ENV)
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
}

/// The chips a workload's metrics describe, in device order, or `None` when
/// that cannot be known.
///
/// The SDK reads one runtime's metrics, which cover the chips that runtime
/// holds. That set is known when every holder holds the same chips (one
/// workload, or a parent and the children that inherited its device fds),
/// and it is everything sysfs reports as held. With no visible holder (other
/// users' processes) sysfs alone tells which chips are held. Holders with
/// different chip sets, or chips held by a process this user cannot see
/// next to one it can, make the attribution ambiguous.
fn metric_targets(held: &[bool], holders: &[Holder]) -> Option<Vec<usize>> {
    let held: Vec<usize> = (0..held.len()).filter(|&i| held[i]).collect();
    let mut sets: Vec<&[usize]> = holders.iter().map(|h| h.chips.as_slice()).collect();
    sets.sort_unstable();
    sets.dedup();
    match sets.as_slice() {
        [] => Some(held),
        [only] if *only == held.as_slice() => Some(held),
        _ => None,
    }
}

/// Spread device-ordered values onto the `targets` chips.
///
/// libtpu reports one value per chip, or per TensorCore on chips with two,
/// for the chips the reading runtime holds. Anything else (no targets, a
/// count that does not divide evenly, more values per chip than a chip has
/// cores) is left unattributed rather than guessed.
fn per_chip(
    values: &[Option<f64>],
    n_chips: usize,
    targets: Option<&[usize]>,
    combine: Combine,
) -> Vec<Option<f64>> {
    let mut out = vec![None; n_chips];
    let Some(targets) = targets.filter(|t| !t.is_empty()) else {
        return out;
    };
    let per = values.len() / targets.len();
    if per == 0 || per > MAX_VALUES_PER_CHIP || per * targets.len() != values.len() {
        return out;
    }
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

fn pid_list(pids: &[u32]) -> String {
    let shown: Vec<String> = pids.iter().take(3).map(|p| p.to_string()).collect();
    let more = pids.len().saturating_sub(3);
    let list = shown.join(", ");
    match (pids.len(), more) {
        (1, _) => format!("pid {list}"),
        (_, 0) => format!("pids {list}"),
        _ => format!("pids {list} (+{more})"),
    }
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

    fn holder(pid: u32, chips: &[usize]) -> Holder {
        Holder {
            pid,
            chips: chips.to_vec(),
        }
    }

    #[test]
    fn values_map_onto_chips_per_chip_or_per_core() {
        let all: &[usize] = &[0, 1];
        assert_eq!(
            per_chip(&vals(&[10.0, 20.0]), 2, Some(all), Combine::Mean),
            [Some(10.0), Some(20.0)]
        );
        // Two TensorCores per chip.
        assert_eq!(
            per_chip(&vals(&[10.0, 30.0, 0.0, 50.0]), 2, Some(all), Combine::Mean),
            [Some(20.0), Some(25.0)]
        );
        assert_eq!(
            per_chip(&vals(&[1.0, 2.0, 3.0, 4.0]), 2, Some(all), Combine::Sum),
            [Some(3.0), Some(7.0)]
        );
        // An unparsable value leaves only its chip empty.
        assert_eq!(
            per_chip(&[None, Some(5.0)], 2, Some(all), Combine::Sum),
            [None, Some(5.0)]
        );
        // Uneven, too many per chip, none, or no targets: nothing is guessed.
        let none = [None; 2];
        assert_eq!(
            per_chip(&vals(&[1.0, 2.0, 3.0]), 2, Some(all), Combine::Sum),
            none
        );
        assert_eq!(per_chip(&vals(&[1.0; 6]), 2, Some(all), Combine::Sum), none);
        assert_eq!(per_chip(&[], 2, Some(all), Combine::Sum), none);
        assert_eq!(per_chip(&vals(&[1.0, 2.0]), 2, None, Combine::Sum), none);
    }

    #[test]
    fn a_subset_workload_on_a_two_core_chip_host_maps_onto_its_own_chips() {
        // v5p-8: 4 chips, a workload with TPU_VISIBLE_CHIPS=2,3. Duty cycle has
        // one value per chip, HBM one per TensorCore: both land on chips 2 and 3.
        let held = [false, false, true, true];
        let targets = metric_targets(&held, &[holder(9, &[2, 3])]);
        assert_eq!(targets.as_deref(), Some(&[2, 3][..]));
        assert_eq!(
            per_chip(&vals(&[40.0, 60.0]), 4, targets.as_deref(), Combine::Mean),
            [None, None, Some(40.0), Some(60.0)]
        );
        assert_eq!(
            per_chip(
                &vals(&[1.0, 2.0, 3.0, 4.0]),
                4,
                targets.as_deref(),
                Combine::Sum
            ),
            [None, None, Some(3.0), Some(7.0)]
        );
    }

    #[test]
    fn targets_follow_the_held_chips_and_never_guess() {
        // A parent and a child sharing its device fd are one workload.
        assert_eq!(
            metric_targets(&[true, false], &[holder(1, &[0]), holder(2, &[0])]),
            Some(vec![0])
        );
        // Two workloads on different chips: whose metrics these are is unknown.
        assert_eq!(
            metric_targets(&[true; 4], &[holder(1, &[0, 1]), holder(2, &[2, 3])]),
            None
        );
        // A visible holder of chip 0, and chip 1 held by someone unseen.
        assert_eq!(metric_targets(&[true, true], &[holder(1, &[0])]), None);
        // Only sysfs knows (other users' processes): the held chips.
        assert_eq!(metric_targets(&[false, true, true], &[]), Some(vec![1, 2]));
    }

    #[test]
    fn notices_explain_every_missing_value() {
        let host = FakeHost::new("tpu-notice");
        tpu(&host, "0000:00:05.0", "0x006f", Node::Vfio(2));
        tpu(&host, "0000:00:06.0", "0x006f", Node::Vfio(3));
        let mut b = TpuBackend::with_root(host.root.clone()).unwrap();
        let notice = |b: &TpuBackend, status: Status, chips: Vec<ChipSample>, held: Vec<bool>| {
            let shown = TpuBackend {
                root: b.root.clone(),
                chips: b.chips.clone(),
                identities: b.identities.clone(),
                current: Arc::new(Sample {
                    chips,
                    held,
                    status,
                    libtpu_version: None,
                    holders: Vec::new(),
                }),
                latest: Arc::new(Mutex::new(None)),
                sampler: None,
            };
            (shown.telemetry_notice(0), shown.telemetry_notice(1))
        };
        b.wait_ready(Duration::from_secs(15));
        #[cfg(all(
            target_os = "linux",
            target_env = "gnu",
            target_pointer_width = "64",
            target_endian = "little"
        ))]
        assert!(b.telemetry_notice(0).unwrap().starts_with("idle"));

        let none = vec![ChipSample::default(); 2];
        let (idle, _) = notice(
            &b,
            Status::Idle { uncertain: true },
            none.clone(),
            vec![false; 2],
        );
        assert!(idle.unwrap().contains("need root"));
        let (hidden, _) = notice(
            &b,
            Status::NoLibrary { pids: vec![] },
            none.clone(),
            vec![true; 2],
        );
        assert!(hidden.unwrap().contains("not visible"));
        let (lib, _) = notice(
            &b,
            Status::NoLibrary {
                pids: vec![1, 2, 3, 4],
            },
            none.clone(),
            vec![true; 2],
        );
        assert!(lib.unwrap().contains("pids 1, 2, 3 (+1)"));
        // Only the held chip is the workload's; its neighbour is idle.
        let (held, idle) = notice(
            &b,
            Status::NoLibrary { pids: vec![7] },
            vec![ChipSample::default(); 2],
            vec![true, false],
        );
        assert!(held.unwrap().contains("pid 7"));
        assert!(idle.unwrap().starts_with("idle"));
        let (err, _) = notice(
            &b,
            Status::Unavailable("connection refused".into()),
            none,
            vec![true; 2],
        );
        assert!(err.unwrap().ends_with("connection refused"));

        let live = ChipSample {
            duty_cycle: Some(50.0),
            ..ChipSample::default()
        };
        let (a, c) = notice(
            &b,
            Status::Live,
            vec![live.clone(), ChipSample::default()],
            vec![true, false],
        );
        assert_eq!(a, None);
        assert!(
            c.unwrap().starts_with("idle"),
            "an unheld chip next to a live one is idle"
        );
        let (_, c) = notice(
            &b,
            Status::Live,
            vec![live, ChipSample::default()],
            vec![true, true],
        );
        assert!(c.unwrap().contains("cannot be attributed"));
        let none = vec![ChipSample::default(); 2];
        let (stale, _) = notice(&b, Status::Stale, none, vec![true; 2]);
        assert!(stale.unwrap().contains("stopped updating"));
    }

    #[cfg(all(
        target_os = "linux",
        target_env = "gnu",
        target_pointer_width = "64",
        target_endian = "little"
    ))]
    #[test]
    fn idle_sysfs_chips_skip_the_proc_scan() {
        let host = FakeHost::new("tpu-idle");
        tpu(&host, "0000:00:05.0", "0x006f", Node::Vfio(2));
        host.symlink("proc/4242/fd/9", "/dev/vfio/2");
        let mut b = TpuBackend::with_root(host.root.clone()).unwrap();
        b.wait_ready(Duration::from_secs(15));
        assert!(b.telemetry_notice(0).unwrap().starts_with("idle"));
        assert!(b.collect_processes().is_empty());
    }

    #[cfg(all(
        target_os = "linux",
        target_env = "gnu",
        target_pointer_width = "64",
        target_endian = "little"
    ))]
    #[test]
    fn a_chip_in_use_by_an_invisible_process_is_not_idle() {
        let host = FakeHost::new("tpu-in-use");
        tpu(&host, "0000:00:05.0", "0x006f", Node::Vfio(2));
        host.write("sys/bus/pci/devices/0000:00:05.0/enable", "1\n");
        if std::env::var_os(LIBTPU_PATH_ENV).is_some() {
            return;
        }
        let mut b = TpuBackend::with_root(host.root.clone()).unwrap();
        b.wait_ready(Duration::from_secs(15));
        let notice = b.telemetry_notice(0).unwrap();
        assert!(notice.contains("not visible"), "{notice}");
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
        host.write("sys/bus/pci/devices/0000:00:06.0/enable", "1\n");
        host.symlink("proc/4242/fd/9", "/dev/vfio/3");

        let mut b = TpuBackend::with_root(host.root.clone()).unwrap();
        b.wait_ready(Duration::from_secs(15));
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
        assert_eq!(b.telemetry_notice(5), None);
        // Chip 1 is held by a process whose libtpu cannot be found: say so.
        #[cfg(all(
            target_os = "linux",
            target_env = "gnu",
            target_pointer_width = "64",
            target_endian = "little"
        ))]
        if std::env::var_os(LIBTPU_PATH_ENV).is_none() {
            let notice = b.telemetry_notice(1).unwrap();
            assert!(
                notice.contains("pid 4242") && notice.contains(LIBTPU_PATH_ENV),
                "{notice}"
            );
        }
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

    #[cfg(all(
        target_os = "linux",
        target_env = "gnu",
        target_pointer_width = "64",
        target_endian = "little"
    ))]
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
