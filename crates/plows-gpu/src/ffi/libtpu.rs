//! libtpu monitoring SDK, loaded at runtime.
//!
//! `libtpu.so` exports `GetLibtpuSdkApi`, which returns a table of C function
//! pointers (the same API the `libtpu.sdk.tpumonitoring` Python module wraps).
//! Its client reads the TPU runtime metrics that a workload's libtpu publishes
//! on localhost, so a separate monitoring process can read duty cycle,
//! TensorCore utilization and HBM use without touching the chips.
//!
//! Google ships no header for this table. The layout below was read from the
//! library and checked against libtpu 0.0.17 and 0.0.54:
//!
//! - The table opens with `{int32 major, int32 minor}` (0.1 in both), then
//!   function pointers. 0.0.17 has 12; 0.0.54 appends runtime-status and
//!   debug-callback entries without changing the version. Only the 12-entry
//!   prefix is declared here, so no read goes past a shorter table.
//! - Every entry takes a pointer to an argument struct (inputs first, then
//!   outputs) and returns a `LibtpuSdk_Error*`, null on success.
//! - Memory comes from glibc `malloc` (libtpu's `operator new` calls it), so
//!   arrays it hands back are released with `free`. A metric has no destroy
//!   entry; [`release_metric`] frees it only after checking its layout
//!   against the values libtpu itself returned, and otherwise leaks it.

use std::ffi::{c_char, c_void, CStr, CString};
use std::io::Read;
use std::mem::ManuallyDrop;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use libloading::Library;

use crate::error::{GpuError, Result};
use crate::ffi::dynlib;

/// The table major version this layout describes.
const SUPPORTED_MAJOR: i32 = 0;

#[repr(C)]
struct Opaque {
    _private: [u8; 0],
}

type Entry = Option<unsafe extern "C" fn(*mut c_void) -> *mut Opaque>;

/// `LibtpuSdk_Api`, the prefix shared by every release that has it.
#[repr(C)]
struct Api {
    major: i32,
    minor: i32,
    error_get_message: Entry,
    error_destroy: Entry,
    error_get_code: Entry,
    client_create: Entry,
    client_destroy: Entry,
    get_chip_coordinates: Entry,
    get_host_name: Entry,
    get_chip_index: Entry,
    get_cartesian_coordinates: Entry,
    get_metric: Entry,
    get_metric_description: Entry,
    get_metric_values: Entry,
}

#[repr(C)]
struct ErrorGetMessageArgs {
    error: *mut Opaque,
    message: *const c_char,
    message_size: usize,
}

#[repr(C)]
struct ErrorGetCodeArgs {
    error: *mut Opaque,
    code: i32,
}

#[repr(C)]
struct HandleArgs {
    handle: *mut Opaque,
}

#[repr(C)]
struct GetMetricArgs {
    client: *mut Opaque,
    metric_name: *const c_char,
    metric: *mut Opaque,
}

#[repr(C)]
struct GetMetricDescriptionArgs {
    metric: *mut Opaque,
    description: *const c_char,
    description_size: usize,
}

#[repr(C)]
struct GetMetricValuesArgs {
    metric: *mut Opaque,
    values: *mut *const c_char,
    num_values: usize,
}

/// One metric reading: a description and one value per device, as text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Metric {
    /// libtpu's description of the metric.
    pub description: String,
    /// Raw values, one per chip or TensorCore, in device order.
    pub values: Vec<String>,
}

/// A loaded libtpu with one SDK client. Use it from one thread.
pub struct LibtpuSdk {
    api: *const Api,
    client: *mut Opaque,
    path: PathBuf,
    version: Option<String>,
    // libtpu starts runtime threads at load that outlive the client; unloading
    // would unmap code they still run, so the library stays mapped for the life
    // of the process.
    _lib: ManuallyDrop<Library>,
}

// SAFETY: the client is created, used and destroyed by whichever single thread
// owns this value; the API table is immutable.
unsafe impl Send for LibtpuSdk {}

impl LibtpuSdk {
    /// Load `path`, check its SDK table and create a client.
    pub fn load(path: &Path) -> Result<Self> {
        // libtpu's initialization rewires process-wide signal handling (it
        // ignores SIGHUP and installs its own termination and crash handlers),
        // which would outlive this call: a monitor whose terminal closes must
        // still exit. Restore the host process's handling afterwards.
        let _signals = SavedSignals::save();
        Self::load_inner(path)
    }

    fn load_inner(path: &Path) -> Result<Self> {
        let lib = unsafe { Library::new(path) }.map_err(|e| {
            tracing::debug!(path = %path.display(), error = %e, "libtpu did not load");
            GpuError::LibraryNotFound {
                candidates: path.display().to_string(),
            }
        })?;
        // SAFETY: `GetLibtpuSdkApi` takes nothing and returns the table pointer.
        let get: unsafe extern "C" fn() -> *const Api =
            unsafe { dynlib::resolve_required(&lib, b"GetLibtpuSdkApi\0", "libtpu") }?;
        let api = unsafe { get() };
        // SAFETY: a non-null table is a static object that lives as long as the library.
        let table = unsafe { api.as_ref() }.ok_or_else(|| {
            GpuError::InitializationFailed("GetLibtpuSdkApi returned null".into())
        })?;
        if table.major != SUPPORTED_MAJOR {
            return Err(GpuError::Unsupported(format!(
                "libtpu SDK API {}.{} (this build reads {SUPPORTED_MAJOR}.x)",
                table.major, table.minor
            )));
        }
        let entries = [
            table.error_get_message,
            table.error_destroy,
            table.error_get_code,
            table.client_create,
            table.client_destroy,
            table.get_metric,
            table.get_metric_description,
            table.get_metric_values,
        ];
        if entries.iter().any(Option::is_none) {
            return Err(GpuError::Unsupported(
                "libtpu SDK table is missing an entry".into(),
            ));
        }
        let mut sdk = Self {
            api,
            client: std::ptr::null_mut(),
            path: path.to_path_buf(),
            version: version(path),
            _lib: ManuallyDrop::new(lib),
        };
        let mut args = HandleArgs {
            handle: std::ptr::null_mut(),
        };
        sdk.call(table.client_create, &mut args)?;
        if args.handle.is_null() {
            return Err(GpuError::InitializationFailed(
                "libtpu SDK returned no client".into(),
            ));
        }
        sdk.client = args.handle;
        Ok(sdk)
    }

    /// Path the library was loaded from.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// libtpu release, when it can be determined (see [`version`]).
    pub fn version(&self) -> Option<&str> {
        self.version.as_deref()
    }

    /// SDK table version, `major.minor`.
    pub fn api_version(&self) -> String {
        let api = self.api();
        format!("{}.{}", api.major, api.minor)
    }

    /// Read one metric, such as `duty_cycle_pct` or `hbm_capacity_usage`.
    /// Fails while no workload publishes runtime metrics.
    pub fn metric(&self, name: &str) -> Result<Metric> {
        let api = self.api();
        let name_c = CString::new(name).map_err(|e| GpuError::Unknown(e.to_string()))?;
        let mut get = GetMetricArgs {
            client: self.client,
            metric_name: name_c.as_ptr(),
            metric: std::ptr::null_mut(),
        };
        self.call(api.get_metric, &mut get)?;
        if get.metric.is_null() {
            return Err(GpuError::DeviceQueryFailed(format!("{name}: no metric")));
        }
        let mut desc = GetMetricDescriptionArgs {
            metric: get.metric,
            description: std::ptr::null(),
            description_size: 0,
        };
        let mut vals = GetMetricValuesArgs {
            metric: get.metric,
            values: std::ptr::null_mut(),
            num_values: 0,
        };
        let read = self
            .call(api.get_metric_description, &mut desc)
            .and_then(|_| self.call(api.get_metric_values, &mut vals));
        let metric = read.map(|_| Metric {
            // SAFETY: both point into the metric, which is still alive.
            description: unsafe { text(desc.description, desc.description_size) },
            values: (0..vals.num_values)
                .map(|i| unsafe { cstr(*vals.values.add(i)) })
                .collect(),
        });
        // SAFETY: the metric came from get_metric, and the pointers recorded in
        // `desc` and `vals` were returned for it by libtpu.
        unsafe { release_metric(get.metric, &desc, &vals) };
        metric
    }

    fn api(&self) -> &Api {
        // SAFETY: checked non-null at load; static for the library's lifetime.
        unsafe { &*self.api }
    }

    fn call<T>(&self, entry: Entry, args: &mut T) -> Result<()> {
        let f = entry.ok_or_else(|| GpuError::Unsupported("libtpu SDK entry".into()))?;
        // SAFETY: every entry takes a pointer to its argument struct; `T` is the
        // `#[repr(C)]` mirror of that struct.
        let error = unsafe { f(args as *mut T as *mut c_void) };
        if error.is_null() {
            Ok(())
        } else {
            Err(self.take_error(error))
        }
    }

    fn take_error(&self, error: *mut Opaque) -> GpuError {
        let api = self.api();
        let mut msg = ErrorGetMessageArgs {
            error,
            message: std::ptr::null(),
            message_size: 0,
        };
        let mut code = ErrorGetCodeArgs { error, code: 0 };
        // SAFETY: `error` is a live error from this library; both calls only read it.
        let text = unsafe {
            if let Some(f) = api.error_get_message {
                f(&mut msg as *mut _ as *mut c_void);
            }
            if let Some(f) = api.error_get_code {
                f(&mut code as *mut _ as *mut c_void);
            }
            text(msg.message, msg.message_size)
        };
        let mut destroy = HandleArgs { handle: error };
        if let Some(f) = api.error_destroy {
            // SAFETY: destroys the error exactly once; `text` was copied out first.
            unsafe { f(&mut destroy as *mut _ as *mut c_void) };
        }
        GpuError::DeviceQueryFailed(format!("libtpu: {text} (code {})", code.code))
    }
}

impl Drop for LibtpuSdk {
    fn drop(&mut self) {
        if self.client.is_null() {
            return;
        }
        let mut args = HandleArgs {
            handle: self.client,
        };
        if let Some(f) = self.api().client_destroy {
            // SAFETY: the client was created by this table and is destroyed once.
            unsafe { f(&mut args as *mut _ as *mut c_void) };
        }
    }
}

/// Signals whose disposition belongs to the host process, not to libtpu:
/// how it is stopped, and how it reports its own crashes. libtpu's other
/// choices (such as ignoring `SIGPROF` for its profiler) are left in place.
const RESTORED_SIGNALS: [libc::c_int; 10] = [
    libc::SIGHUP,
    libc::SIGINT,
    libc::SIGQUIT,
    libc::SIGTERM,
    libc::SIGSEGV,
    libc::SIGBUS,
    libc::SIGILL,
    libc::SIGFPE,
    libc::SIGABRT,
    libc::SIGTRAP,
];

/// Signal dispositions saved on creation and restored on drop.
struct SavedSignals(Vec<(libc::c_int, libc::sigaction)>);

impl SavedSignals {
    fn save() -> Self {
        Self(
            RESTORED_SIGNALS
                .iter()
                .filter_map(|&sig| {
                    // SAFETY: querying a valid signal's disposition into zeroed storage.
                    let mut old: libc::sigaction = unsafe { std::mem::zeroed() };
                    let ok = unsafe { libc::sigaction(sig, std::ptr::null(), &mut old) } == 0;
                    ok.then_some((sig, old))
                })
                .collect(),
        )
    }
}

impl Drop for SavedSignals {
    fn drop(&mut self) {
        for (sig, old) in &self.0 {
            // SAFETY: reinstalls a disposition the kernel returned for this signal.
            unsafe { libc::sigaction(*sig, old, std::ptr::null_mut()) };
        }
    }
}

/// libc++ `std::string` in the layout libtpu is built with: a long string
/// is `{data, size, capacity | 1 << 63}`; a short one keeps up to 22 bytes
/// inline and its size in the last byte, whose top bit is then clear.
#[repr(C)]
struct CxxString {
    words: [usize; 3],
}

impl CxxString {
    fn is_long(&self) -> bool {
        self.words[2] >> (usize::BITS - 1) == 1
    }

    /// `(data, size)` as `std::string::data()` and `size()` would return them.
    fn view(&self) -> (*const c_char, usize) {
        if self.is_long() {
            (self.words[0] as *const c_char, self.words[1])
        } else {
            let size = self.words[2] >> (usize::BITS - 8);
            (self.words.as_ptr() as *const c_char, size)
        }
    }
}

/// libtpu's metric object: a description and a vector of values.
#[repr(C)]
struct CxxMetric {
    description: CxxString,
    data: *mut CxxString,
    size: usize,
    capacity: usize,
}

static LAYOUT_WARNED: AtomicBool = AtomicBool::new(false);

/// Free a metric and the value array returned for it.
///
/// The value array is always freed. The metric itself is freed only when its
/// fields decode to exactly the description and values libtpu returned for
/// it; a libtpu with a different layout would fail that check, so its
/// metrics are leaked (with one warning) rather than freed wrongly.
///
/// # Safety
///
/// `metric` came from `get_metric`; `desc` and `vals` hold what
/// `get_metric_description` and `get_metric_values` returned for it.
unsafe fn release_metric(
    metric: *mut Opaque,
    desc: &GetMetricDescriptionArgs,
    vals: &GetMetricValuesArgs,
) {
    let values: &[*const c_char] = if vals.values.is_null() {
        &[]
    } else {
        // SAFETY: libtpu returned `num_values` pointers.
        unsafe { std::slice::from_raw_parts(vals.values, vals.num_values) }
    };
    // SAFETY: per the caller; a mismatch below means the read was harmless
    // (inside the metric allocation, which is at least this large) but the
    // layout is not the one described here.
    let m = unsafe { &*(metric as *const CxxMetric) };
    let verified = !desc.description.is_null()
        && m.description.view() == (desc.description, desc.description_size)
        && m.size == values.len()
        && m.capacity >= m.size
        && (m.size == 0 || !m.data.is_null())
        && values.iter().enumerate().all(|(i, &v)| {
            // SAFETY: `i < size <= capacity` entries of `data` are initialized.
            let s = unsafe { &*m.data.add(i) };
            let (ptr, len) = s.view();
            // SAFETY: `v` is a NUL-terminated string libtpu returned.
            ptr == v && len == unsafe { CStr::from_ptr(v) }.to_bytes().len()
        });
    if verified {
        // SAFETY: libtpu allocated each of these with glibc malloc (its
        // `operator new`), and nothing else refers to them now.
        unsafe {
            for i in 0..m.size {
                let s = &*m.data.add(i);
                if s.is_long() {
                    libc::free(s.words[0] as *mut c_void);
                }
            }
            if m.description.is_long() {
                libc::free(m.description.words[0] as *mut c_void);
            }
            libc::free(m.data as *mut c_void);
            libc::free(metric as *mut c_void);
        }
    } else if !LAYOUT_WARNED.swap(true, Ordering::Relaxed) {
        tracing::warn!("unrecognized libtpu metric layout; metric objects will not be freed");
    }
    // SAFETY: the array was malloc'd by libtpu for this call and is ours to free.
    unsafe { libc::free(vals.values as *mut c_void) };
}

/// # Safety
/// `ptr` is null or points to `len` readable bytes.
unsafe fn text(ptr: *const c_char, len: usize) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let bytes = unsafe { std::slice::from_raw_parts(ptr as *const u8, len) };
    String::from_utf8_lossy(bytes).into_owned()
}

/// # Safety
/// `ptr` is null or a NUL-terminated string.
unsafe fn cstr(ptr: *const c_char) -> String {
    if ptr.is_null() {
        return String::new();
    }
    unsafe { CStr::from_ptr(ptr) }
        .to_string_lossy()
        .into_owned()
}

/// libtpu release for the library at `path`, without loading it.
///
/// A pip install keeps `libtpu-<version>.dist-info/METADATA` beside the
/// package directory, which gives the release (`0.0.17`). Otherwise the
/// library's own build stamp is used (`built Jun 12 2025`).
pub fn version(path: &Path) -> Option<String> {
    dist_info_version(path).or_else(|| build_stamp(path))
}

fn dist_info_version(path: &Path) -> Option<String> {
    let site = path.parent()?.parent()?;
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(site)
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("libtpu") && n.ends_with(".dist-info"))
        })
        .collect();
    dirs.sort();
    dirs.iter().find_map(|d| {
        let meta = std::fs::read_to_string(d.join("METADATA")).ok()?;
        meta.lines()
            .find_map(|l| l.strip_prefix("Version:"))
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    })
}

/// Scan the library for `Built on <Mon DD YYYY>`. Runs once per load, off
/// the caller's thread.
fn build_stamp(path: &Path) -> Option<String> {
    const NEEDLE: &[u8] = b"Built on ";
    const KEEP: usize = 32;
    let mut file = std::fs::File::open(path).ok()?;
    let mut buf = vec![0u8; 1 << 20];
    let mut carry = 0usize;
    loop {
        let n = file.read(&mut buf[carry..]).ok()?;
        if n == 0 {
            return None;
        }
        let filled = carry + n;
        if let Some(at) = buf[..filled]
            .windows(NEEDLE.len())
            .position(|w| w == NEEDLE)
        {
            // Make sure the date that follows is in the buffer.
            let mut end = (at + NEEDLE.len() + 11).min(filled);
            if end < at + NEEDLE.len() + 11 && filled < buf.len() {
                let more = file.read(&mut buf[filled..]).ok()?;
                end = (at + NEEDLE.len() + 11).min(filled + more);
            }
            let date = std::str::from_utf8(&buf[at + NEEDLE.len()..end]).ok()?;
            return Some(format!("built {}", date.trim()));
        }
        // Keep a tail so a needle split across reads is still found.
        let keep = KEEP.min(filled);
        buf.copy_within(filled - keep..filled, 0);
        carry = keep;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signal_handling_is_restored() {
        let ignored = |sig| {
            let mut cur: libc::sigaction = unsafe { std::mem::zeroed() };
            unsafe { libc::sigaction(sig, std::ptr::null(), &mut cur) };
            cur.sa_sigaction == libc::SIG_IGN
        };
        assert!(!ignored(libc::SIGQUIT));
        {
            let _saved = SavedSignals::save();
            // What libtpu initialization does to SIGHUP, on a signal the test runner leaves alone.
            unsafe { libc::signal(libc::SIGQUIT, libc::SIG_IGN) };
            assert!(ignored(libc::SIGQUIT));
        }
        assert!(!ignored(libc::SIGQUIT));
    }

    #[test]
    fn decodes_both_string_forms() {
        let short = CxxString {
            words: [u64::from_le_bytes(*b"duty_cyc") as usize, 0, 5usize << 56],
        };
        assert!(!short.is_long());
        assert_eq!(short.view().1, 5);
        let long = CxxString {
            words: [0x1000, 40, (1usize << 63) | 48],
        };
        assert!(long.is_long());
        assert_eq!(long.view(), (0x1000 as *const c_char, 40));
    }

    #[test]
    fn reads_the_pip_release_beside_the_library() {
        let root = std::env::temp_dir().join(format!("plows-libtpu-{}", std::process::id()));
        let pkg = root.join("site-packages/libtpu");
        std::fs::create_dir_all(&pkg).unwrap();
        let info = root.join("site-packages/libtpu-0.0.54.dist-info");
        std::fs::create_dir_all(&info).unwrap();
        std::fs::write(
            info.join("METADATA"),
            "Metadata-Version: 2.1\nName: libtpu\nVersion: 0.0.54\n",
        )
        .unwrap();
        let lib = pkg.join("libtpu.so");
        std::fs::write(&lib, b"\x7fELF...").unwrap();
        assert_eq!(version(&lib).as_deref(), Some("0.0.54"));

        // No dist-info: fall back to the build stamp, even across a read boundary.
        std::fs::remove_dir_all(&info).unwrap();
        let mut bytes = vec![b'x'; (1 << 20) - 4];
        bytes.extend_from_slice(b"Built on Jun 12 2025 16:39:57 (1749771597)\0");
        std::fs::write(&lib, &bytes).unwrap();
        assert_eq!(version(&lib).as_deref(), Some("built Jun 12 2025"));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
