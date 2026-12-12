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
//!
//! The metric layout (libc++ strings and vectors) is that of the 64-bit
//! little-endian builds Google ships, so this module only exists there.

use std::ffi::{c_char, c_void, CStr, CString};
use std::io::{Read, Seek, SeekFrom};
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
    ///
    /// With `check_owner`, the library and every directory above it must be
    /// owned by root, this user or (under sudo) the invoking user, and
    /// writable by no one else ([`trusted_path`]): libraries are found through
    /// other processes' memory maps, and a privileged monitor must not run
    /// code another user controls. Since no other user can change any part
    /// of such a path, it cannot be swapped between the check and the load.
    /// An explicitly configured path is the operator's choice and is loaded
    /// without the check.
    pub fn load(path: &Path, check_owner: bool) -> Result<Self> {
        if check_owner {
            trusted_path(path).map_err(|why| {
                tracing::info!(path = %path.display(), "not loading libtpu: {why}");
                GpuError::InitializationFailed(format!("{}: {why}", path.display()))
            })?;
        }
        // libtpu's initialization rewires process-wide signal handling (it
        // ignores SIGHUP and installs its own termination and crash handlers),
        // which would outlive this call: a monitor whose terminal closes must
        // still exit. Restore the host process's handling afterwards.
        let mut signals = SavedSignals::save();
        let sdk = Self::load_inner(path, &mut signals.library_base);
        drop(signals);
        sdk
    }

    // Loaded by its own path: libtpu finds itself by the name it was loaded
    // under, and stalls when that is a `/proc/self/fd` link.
    fn load_inner(path: &Path, base: &mut Option<usize>) -> Result<Self> {
        let lib = unsafe { Library::new(path) }.map_err(|e| {
            tracing::debug!(path = %path.display(), error = %e, "libtpu did not load");
            GpuError::LibraryNotFound {
                candidates: path.display().to_string(),
            }
        })?;
        // Its initializers have run and its threads may be running: never
        // unload it, on any path out of here.
        let lib = ManuallyDrop::new(lib);
        // SAFETY: `GetLibtpuSdkApi` takes nothing and returns the table pointer.
        let get: unsafe extern "C" fn() -> *const Api =
            unsafe { dynlib::resolve_required(&lib, b"GetLibtpuSdkApi\0", "libtpu") }?;
        *base = library_base(get as *const c_void);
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
            _lib: lib,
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
            .and_then(|_| self.call(api.get_metric_values, &mut vals))
            .and_then(|_| {
                if vals.values.is_null() && vals.num_values > 0 {
                    Err(GpuError::DeviceQueryFailed(format!(
                        "{name}: no value array"
                    )))
                } else {
                    Ok(())
                }
            });
        let metric = read.map(|_| Metric {
            // SAFETY: both point into the metric, which is still alive; the
            // value array was checked above and null entries read as empty.
            description: unsafe { text(desc.description, desc.description_size) },
            values: unsafe { value_ptrs(&vals) }
                .iter()
                .map(|&v| unsafe { cstr(v) })
                .collect(),
        });
        // SAFETY: the metric came from get_metric, and the pointers recorded in
        // `desc` and `vals` were returned for it by libtpu.
        unsafe { release_metric(get.metric, &desc, &vals, metric.is_ok()) };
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

/// Signal dispositions saved on creation; on drop, those libtpu changed are
/// restored.
struct SavedSignals {
    saved: Vec<(libc::c_int, libc::sigaction)>,
    /// Load address of the library, once known: handlers inside it are
    /// libtpu's.
    library_base: Option<usize>,
}

impl SavedSignals {
    fn save() -> Self {
        Self {
            library_base: None,
            saved: RESTORED_SIGNALS
                .iter()
                .filter_map(|&sig| {
                    // SAFETY: querying a valid signal's disposition into zeroed storage.
                    let mut old: libc::sigaction = unsafe { std::mem::zeroed() };
                    let ok = unsafe { libc::sigaction(sig, std::ptr::null(), &mut old) } == 0;
                    ok.then_some((sig, old))
                })
                .collect(),
        }
    }
}

impl Drop for SavedSignals {
    fn drop(&mut self) {
        for (sig, old) in &self.saved {
            // SAFETY: querying a valid signal's disposition into zeroed storage.
            let mut now: libc::sigaction = unsafe { std::mem::zeroed() };
            if unsafe { libc::sigaction(*sig, std::ptr::null(), &mut now) } != 0 {
                continue;
            }
            if set_by_libtpu(&now, old, self.library_base) {
                // SAFETY: reinstalls a disposition the kernel returned for this signal.
                unsafe { libc::sigaction(*sig, old, std::ptr::null_mut()) };
            }
        }
    }
}

/// Whether a disposition changed since `old` was saved is libtpu's doing.
/// Other threads may install handlers while the library loads (an async
/// runtime registering its shutdown signals); those are kept. libtpu either
/// ignores or defaults a signal, or installs a handler inside itself, which
/// is recognised by the library's load address (`base`), whatever its file
/// is called.
fn set_by_libtpu(now: &libc::sigaction, old: &libc::sigaction, base: Option<usize>) -> bool {
    let handler = now.sa_sigaction;
    if handler == old.sa_sigaction {
        return false;
    }
    if handler == libc::SIG_IGN || handler == libc::SIG_DFL {
        return true;
    }
    base.is_some() && library_base(handler as *const c_void) == base
}

/// Load address of the shared object containing `addr`.
fn library_base(addr: *const c_void) -> Option<usize> {
    // SAFETY: dladdr only inspects the loader's tables for this address.
    let mut info: libc::Dl_info = unsafe { std::mem::zeroed() };
    let found = unsafe { libc::dladdr(addr, &mut info) } != 0;
    (found && !info.dli_fbase.is_null()).then_some(info.dli_fbase as usize)
}

/// Whether `gid` is `uid`'s own group: its primary group, with no other user
/// listed as a member. Unknown users or groups (say, an unreachable
/// directory service) count as shared.
fn private_group(uid: u32, gid: u32) -> bool {
    let mut buf = vec![0 as c_char; 64 * 1024];
    // SAFETY: the *_r lookups write only into the given structs and buffer,
    // and the results are read before the buffer is reused.
    unsafe {
        let mut pw: libc::passwd = std::mem::zeroed();
        let mut found: *mut libc::passwd = std::ptr::null_mut();
        if libc::getpwuid_r(uid, &mut pw, buf.as_mut_ptr(), buf.len(), &mut found) != 0
            || found.is_null()
            || pw.pw_gid != gid
        {
            return false;
        }
        let mut gr: libc::group = std::mem::zeroed();
        let mut found: *mut libc::group = std::ptr::null_mut();
        if libc::getgrgid_r(gid, &mut gr, buf.as_mut_ptr(), buf.len(), &mut found) != 0
            || found.is_null()
        {
            return false;
        }
        // Members are a null-terminated list; the owner alone may appear.
        let mut member = gr.gr_mem;
        while !member.is_null() && !(*member).is_null() {
            if CStr::from_ptr(*member).to_bytes() != CStr::from_ptr(pw.pw_name).to_bytes() {
                return false;
            }
            member = member.add(1);
        }
        true
    }
}

/// Why the library at `path` may not be loaded by this process, if it may
/// not: the file and each directory above it must be owned by a trusted user
/// ([`trusted_meta`]) and not be symlinks, so nobody else can replace any
/// part of the path.
///
/// A path through `/proc/<pid>/root` (a workload's library, as its memory
/// map names it, already resolved) is checked inside that root, the root
/// itself included; any other path is resolved first.
fn trusted_path(path: &Path) -> std::result::Result<(), String> {
    use std::path::Component;
    let parts: Vec<Component> = path.components().collect();
    // Index of the `root` in `.../proc/<pid>/root/...`, if any.
    let proc_root = parts.windows(3).position(|w| {
        w[0].as_os_str() == "proc"
            && w[1]
                .as_os_str()
                .to_str()
                .is_some_and(|p| p.parse::<u32>().is_ok())
            && w[2].as_os_str() == "root"
    });
    let (path, stop) = match proc_root {
        Some(at) => {
            let root: PathBuf = parts[..at + 3].iter().collect();
            (path.to_path_buf(), Some(root))
        }
        None => (
            std::fs::canonicalize(path).map_err(|e| e.to_string())?,
            None,
        ),
    };
    let file = std::fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
    if !file.is_file() {
        return Err("not a regular file".into());
    }
    trusted_meta(&file).map_err(|why| format!("{}: {why}", path.display()))?;
    for dir in path.ancestors().skip(1) {
        let at_stop = stop.as_deref() == Some(dir);
        // The workload's root is a link to its `/`: check where it leads.
        let meta = if at_stop {
            std::fs::metadata(dir)
        } else {
            std::fs::symlink_metadata(dir)
        }
        .map_err(|e| e.to_string())?;
        if !meta.is_dir() {
            return Err(format!("{}: not a directory", dir.display()));
        }
        // In a sticky directory (/tmp) others may add entries but not rename
        // or remove ours, and the entry below was checked itself.
        let sticky = {
            use std::os::unix::fs::MetadataExt;
            meta.mode() & 0o1000 != 0
        };
        if !sticky {
            trusted_meta(&meta).map_err(|why| format!("{}: {why}", dir.display()))?;
        }
        if at_stop {
            break;
        }
    }
    Ok(())
}

/// Why an inode may not be trusted, if it may not: it must be owned by root,
/// this user or (under sudo) the invoking user, and writable by no one else.
fn trusted_meta(meta: &std::fs::Metadata) -> std::result::Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    if meta.mode() & 0o002 != 0 {
        return Err("writable by others".into());
    }
    // umask 002 with per-user groups (the Ubuntu default) makes files
    // group-writable by a group only their owner is in: that is fine.
    if meta.mode() & 0o020 != 0 && !private_group(meta.uid(), meta.gid()) {
        return Err(format!(
            "writable by group {}, which other users may share",
            meta.gid()
        ));
    }
    // SAFETY: geteuid cannot fail.
    let euid = unsafe { libc::geteuid() };
    // Root's environment is set by whoever ran sudo, who may use root anyway.
    let invoker = (euid == 0)
        .then(|| std::env::var("SUDO_UID").ok()?.parse::<u32>().ok())
        .flatten();
    let owner = meta.uid();
    if owner == 0 || owner == euid || Some(owner) == invoker {
        Ok(())
    } else {
        Err(format!(
            "owned by uid {owner}; set {} to load it anyway",
            crate::backend::LIBTPU_PATH_ENV
        ))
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

/// The value pointers `get_metric_values` returned.
///
/// # Safety
///
/// `vals` holds what `get_metric_values` returned: null, or `num_values`
/// pointers.
unsafe fn value_ptrs(vals: &GetMetricValuesArgs) -> &[*const c_char] {
    if vals.values.is_null() {
        &[]
    } else {
        // SAFETY: per the caller.
        unsafe { std::slice::from_raw_parts(vals.values, vals.num_values) }
    }
}

/// Free a metric and the value array returned for it.
///
/// Both are freed only when the read was `complete` and its fields decode to exactly the description and
/// values libtpu returned for it; a libtpu with a different layout would fail
/// that check, so its metrics are leaked (with one warning) rather than freed
/// wrongly. An incomplete read (a transient error) proves nothing about the
/// layout and leaks quietly.
///
/// # Safety
///
/// `metric` came from `get_metric`; `desc` and `vals` hold what
/// `get_metric_description` and `get_metric_values` returned for it.
unsafe fn release_metric(
    metric: *mut Opaque,
    desc: &GetMetricDescriptionArgs,
    vals: &GetMetricValuesArgs,
    complete: bool,
) {
    // SAFETY: per the caller.
    let values = unsafe { value_ptrs(vals) };
    // SAFETY: per the caller; a mismatch below means the read was harmless
    // (inside the metric allocation, which is at least this large) but the
    // layout is not the one described here.
    let m = unsafe { &*(metric as *const CxxMetric) };
    let verified = complete
        && !desc.description.is_null()
        && m.description.view() == (desc.description, desc.description_size)
        && m.size == values.len()
        && m.capacity >= m.size
        // An empty vector proves nothing about the words after the
        // description unless they are exactly an empty vector's.
        && if m.size == 0 {
            m.data.is_null() && m.capacity == 0
        } else {
            !m.data.is_null()
        }
        && values.iter().enumerate().all(|(i, &v)| {
            if v.is_null() {
                return false;
            }
            // SAFETY: `i < size <= capacity` entries of `data` are initialized.
            let s = unsafe { &*m.data.add(i) };
            let (ptr, len) = s.view();
            // SAFETY: `v` is a non-null NUL-terminated string libtpu returned.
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
        // SAFETY: the array was malloc'd by libtpu for this call (the
        // verified layout is the one where it is) and is ours to free.
        unsafe { libc::free(vals.values as *mut c_void) };
    } else if complete && !LAYOUT_WARNED.swap(true, Ordering::Relaxed) {
        tracing::warn!("unrecognized libtpu metric layout; metric objects will not be freed");
    }
    // Unverified: the value array is leaked with the metric, since how it
    // was allocated is exactly what could not be confirmed.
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

/// Find `Built on <Mon DD YYYY>` in the library's `.rodata`, where libtpu
/// keeps it near the start. Only that region is read (libtpu is several
/// hundred MB); a file that is not ELF is scanned from its start.
fn build_stamp(path: &Path) -> Option<String> {
    const NEEDLE: &[u8] = b"Built on ";
    const KEEP: usize = 32;
    const MAX_SCAN: u64 = 16 << 20;
    let mut file = std::fs::File::open(path).ok()?;
    let (start, len) = rodata(&mut file).unwrap_or((0, MAX_SCAN));
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut file = file.take(len.min(MAX_SCAN));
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

/// `(offset, size)` of the `.rodata` section of a 64-bit little-endian ELF.
fn rodata(file: &mut std::fs::File) -> Option<(u64, u64)> {
    let mut read_at = |offset: u64, len: usize| -> Option<Vec<u8>> {
        let mut buf = vec![0u8; len];
        file.seek(SeekFrom::Start(offset)).ok()?;
        file.read_exact(&mut buf).ok()?;
        Some(buf)
    };
    let u16_at = |b: &[u8], i: usize| u16::from_le_bytes([b[i], b[i + 1]]) as usize;
    let u64_at = |b: &[u8], i: usize| u64::from_le_bytes(b[i..i + 8].try_into().unwrap());
    let header = read_at(0, 64)?;
    // ELF magic, 64-bit, little-endian.
    if header[..4] != *b"\x7fELF" || header[4] != 2 || header[5] != 1 {
        return None;
    }
    let (shoff, shentsize) = (u64_at(&header, 0x28), u16_at(&header, 0x3a));
    let (shnum, shstrndx) = (u16_at(&header, 0x3c), u16_at(&header, 0x3e));
    // Real section headers are 64 bytes; bound a malformed file's read.
    if !(64..=1024).contains(&shentsize) || shnum == 0 || shstrndx >= shnum || shnum > 4096 {
        return None;
    }
    let table = read_at(shoff, shentsize * shnum)?;
    let section = |i: usize| &table[i * shentsize..i * shentsize + 64];
    let strtab = section(shstrndx);
    let (str_off, str_len) = (u64_at(strtab, 0x18), u64_at(strtab, 0x20));
    let names = read_at(str_off, usize::try_from(str_len.min(1 << 20)).ok()?)?;
    (0..shnum).map(section).find_map(|sh| {
        let name_at = u32::from_le_bytes(sh[..4].try_into().unwrap()) as usize;
        let name = names.get(name_at..)?.split(|&b| b == 0).next()?;
        (name == b".rodata").then(|| (u64_at(sh, 0x18), u64_at(sh, 0x20)))
    })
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

    extern "C" fn host_handler(_: libc::c_int) {}

    #[test]
    fn a_handler_installed_meanwhile_by_the_host_is_kept() {
        let handler = |sig| {
            let mut cur: libc::sigaction = unsafe { std::mem::zeroed() };
            unsafe { libc::sigaction(sig, std::ptr::null(), &mut cur) };
            cur.sa_sigaction
        };
        let before = handler(libc::SIGTRAP);
        {
            let _saved = SavedSignals::save();
            // Another thread (say, an async runtime) installs its own handler.
            unsafe {
                libc::signal(
                    libc::SIGTRAP,
                    host_handler as *const () as libc::sighandler_t,
                )
            };
        }
        assert_eq!(
            handler(libc::SIGTRAP),
            host_handler as *const () as libc::sighandler_t
        );
        unsafe { libc::signal(libc::SIGTRAP, before) };
    }

    #[test]
    fn handlers_inside_the_loaded_library_are_libtpus() {
        let mut old: libc::sigaction = unsafe { std::mem::zeroed() };
        old.sa_sigaction = libc::SIG_DFL;
        let mut now: libc::sigaction = unsafe { std::mem::zeroed() };
        now.sa_sigaction = host_handler as *const () as libc::sighandler_t;
        let here = library_base(host_handler as *const () as *const c_void);
        assert!(here.is_some());
        // Inside the library that was loaded, whatever its file name.
        assert!(set_by_libtpu(&now, &old, here));
        // Elsewhere, or before the library's address is known: kept.
        assert!(!set_by_libtpu(&now, &old, Some(1)));
        assert!(!set_by_libtpu(&now, &old, None));
        now.sa_sigaction = libc::SIG_IGN;
        assert!(set_by_libtpu(&now, &old, None));
    }

    #[test]
    fn only_paths_no_one_else_can_change_are_loaded() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let set =
            |p: &Path, mode| std::fs::set_permissions(p, PermissionsExt::from_mode(mode)).unwrap();
        // Not under /tmp, whose sticky world-writable directory is itself untrusted.
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("../../target/owner-test-{}", std::process::id()));
        let lib = dir.join("libtpu/libtpu.so");
        std::fs::create_dir_all(lib.parent().unwrap()).unwrap();
        std::fs::write(&lib, b"elf").unwrap();
        set(&lib, 0o644);
        // A build sandbox (Nix's user namespace) leaves `/` to an unmapped
        // owner, so nothing under it is trusted: there the ownership cases
        // are skipped, and only the refusal of `/` itself is checked.
        let root_trusted = trusted_meta(&std::fs::metadata("/").unwrap()).is_ok();
        let ancestors_ok = trusted_path(&lib);
        if root_trusted {
            // A world-writable file or directory on the way is refused.
            set(&lib, 0o666);
            assert!(trusted_path(&lib)
                .unwrap_err()
                .contains("writable by others"));
            set(&lib, 0o644);
            set(lib.parent().unwrap(), 0o777);
            assert!(trusted_path(&lib)
                .unwrap_err()
                .contains("writable by others"));
            set(lib.parent().unwrap(), 0o755);
            // Group-writable: fine exactly when the group is the owner's own.
            set(&lib, 0o664);
            let meta = std::fs::metadata(&lib).unwrap();
            assert_eq!(
                trusted_path(&lib).is_ok(),
                private_group(meta.uid(), meta.gid())
            );
            set(&lib, 0o644);
            // A symlinked library is followed to the real one and checked there.
            let link = dir.join("link.so");
            std::os::unix::fs::symlink(&lib, &link).unwrap();
            assert_eq!(trusted_path(&link), Ok(()));
        }
        // Our own file in a sticky world-writable directory (/tmp) is fine;
        // a file others can write there is not, and is never loaded.
        let tmp = std::env::temp_dir().join(format!("plows-owner-{}.so", std::process::id()));
        std::fs::write(&tmp, b"elf").unwrap();
        set(&tmp, 0o644);
        if root_trusted {
            assert_eq!(trusted_path(&tmp), Ok(()));
        }
        set(&tmp, 0o666);
        assert!(trusted_path(&tmp).is_err());
        assert!(LibtpuSdk::load(&tmp, true).is_err());
        std::fs::remove_file(&tmp).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(!private_group(0, u32::MAX - 1));
        match ancestors_ok {
            Ok(()) => assert!(root_trusted),
            Err(why) => assert!(!root_trusted && why.starts_with("/: "), "{why}"),
        }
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
