//! Shared macOS native access: CoreFoundation ownership, the IOKit registry,
//! sysctl, the SMC and the GPU driver's `IOAccelerator` entries.
//!
//! Every raw handle is owned and released here; callers get plain Rust values.
//! IOKit is loaded at runtime from the OS framework, like the rest of the
//! Apple backend, so nothing new is linked.

// Some helpers (CF dictionary lookup, sysctl numbers, system power) are used
// only by the Apple Silicon backend.
#![cfg_attr(not(target_arch = "aarch64"), allow(dead_code))]

use crate::macos::{
    parse_accelerator, parse_performance_statistics, parse_user_client, sensor_role, smc_value,
    AcceleratorInfo, ClientUsage, DriverStats, Plist, SensorRole,
};
use crate::FanReading;
use core_foundation_sys::{
    array::{CFArrayGetCount, CFArrayGetTypeID, CFArrayGetValueAtIndex},
    base::{CFGetTypeID, CFRelease},
    data::{CFDataGetBytePtr, CFDataGetLength, CFDataGetTypeID},
    dictionary::{
        CFDictionaryGetCount, CFDictionaryGetKeysAndValues, CFDictionaryGetTypeID,
        CFDictionaryGetValue,
    },
    number::{
        kCFNumberFloat64Type, kCFNumberSInt64Type, CFBooleanGetTypeID, CFBooleanGetValue,
        CFNumberGetTypeID, CFNumberGetValue, CFNumberIsFloatType,
    },
    string::{
        kCFStringEncodingUTF8, CFStringCreateWithCString, CFStringGetCString, CFStringGetTypeID,
    },
};
use std::{
    collections::BTreeMap,
    ffi::{c_void, CStr, CString},
    mem::size_of,
    ptr::{null, null_mut},
};

pub(crate) type Ref = *const c_void;

pub(crate) const IOKIT: &str = "/System/Library/Frameworks/IOKit.framework/IOKit";

/// Own one Create/Copy-rule CoreFoundation reference.
pub(crate) struct Owned(pub(crate) Ref);
impl Owned {
    pub(crate) fn new(raw: Ref) -> Option<Self> {
        (!raw.is_null()).then_some(Self(raw))
    }
}
impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: every Owned originates from a Create/Copy API returning a CF object.
        unsafe {
            CFRelease(self.0);
        }
    }
}

pub(crate) fn cf_string(value: &str) -> Option<Owned> {
    let value = CString::new(value).ok()?;
    // SAFETY: CString is terminated and copied by CoreFoundation.
    Owned::new(
        unsafe { CFStringCreateWithCString(null(), value.as_ptr(), kCFStringEncodingUTF8) }.cast(),
    )
}

pub(crate) fn string(raw: Ref) -> Option<String> {
    if raw.is_null() {
        return None;
    }
    let mut buf = [0 as std::ffi::c_char; 512];
    // SAFETY: pointer is a live borrowed CF value; verify type before conversion.
    unsafe {
        if CFGetTypeID(raw) != CFStringGetTypeID()
            || CFStringGetCString(
                raw.cast(),
                buf.as_mut_ptr(),
                buf.len() as isize,
                kCFStringEncodingUTF8,
            ) == 0
        {
            return None;
        }
        Some(CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned())
    }
}

pub(crate) fn get(dict: Ref, key: &str) -> Ref {
    let Some(key) = cf_string(key) else {
        return null();
    };
    // SAFETY: callers provide a live CFDictionary; returned value is borrowed.
    unsafe {
        if dict.is_null() || CFGetTypeID(dict) != CFDictionaryGetTypeID() {
            return null();
        }
        CFDictionaryGetValue(dict.cast(), key.0)
    }
}

/// Largest container or data value converted into a [`Plist`].
const MAX_ITEMS: isize = 4096;
const MAX_DEPTH: u32 = 6;

/// Convert a borrowed CoreFoundation value into an owned [`Plist`].
/// Unsupported types, oversized values and deep nesting are skipped.
pub(crate) fn plist(raw: Ref) -> Option<Plist> {
    plist_at(raw, 0)
}

fn plist_at(raw: Ref, depth: u32) -> Option<Plist> {
    if raw.is_null() || depth > MAX_DEPTH {
        return None;
    }
    // SAFETY: raw is a live borrowed CF object; each accessor is called only
    // after its type id matched, and borrowed children are not retained.
    unsafe {
        let ty = CFGetTypeID(raw);
        if ty == CFStringGetTypeID() {
            string(raw).map(Plist::Str)
        } else if ty == CFNumberGetTypeID() {
            if CFNumberIsFloatType(raw.cast()) != 0 {
                let mut v = 0f64;
                (CFNumberGetValue(
                    raw.cast(),
                    kCFNumberFloat64Type,
                    (&mut v as *mut f64).cast(),
                ))
                .then_some(Plist::Float(v))
            } else {
                let mut v = 0i64;
                (CFNumberGetValue(raw.cast(), kCFNumberSInt64Type, (&mut v as *mut i64).cast()))
                    .then_some(Plist::Int(v))
            }
        } else if ty == CFBooleanGetTypeID() {
            Some(Plist::Bool(CFBooleanGetValue(raw.cast())))
        } else if ty == CFDataGetTypeID() {
            let len = CFDataGetLength(raw.cast());
            if !(0..=MAX_ITEMS * 16).contains(&len) {
                return None;
            }
            let ptr = CFDataGetBytePtr(raw.cast());
            if ptr.is_null() {
                return Some(Plist::Data(Vec::new()));
            }
            Some(Plist::Data(
                std::slice::from_raw_parts(ptr, len as usize).to_vec(),
            ))
        } else if ty == CFArrayGetTypeID() {
            let n = CFArrayGetCount(raw.cast());
            if !(0..=MAX_ITEMS).contains(&n) {
                return None;
            }
            Some(Plist::Array(
                (0..n)
                    .filter_map(|i| plist_at(CFArrayGetValueAtIndex(raw.cast(), i), depth + 1))
                    .collect(),
            ))
        } else if ty == CFDictionaryGetTypeID() {
            let n = CFDictionaryGetCount(raw.cast());
            if !(0..=MAX_ITEMS).contains(&n) {
                return None;
            }
            let mut keys = vec![null(); n as usize];
            let mut values = vec![null(); n as usize];
            CFDictionaryGetKeysAndValues(raw.cast(), keys.as_mut_ptr(), values.as_mut_ptr());
            let mut map = BTreeMap::new();
            for (k, v) in keys.into_iter().zip(values) {
                if let (Some(k), Some(v)) = (string(k), plist_at(v, depth + 1)) {
                    map.insert(k, v);
                }
            }
            Some(Plist::Dict(map))
        } else {
            None
        }
    }
}

macro_rules! dynamic_api {
    ($name:ident { $($field:ident : $symbol:literal : $ty:ty),* $(,)? }) => {
        pub(crate) struct $name { $(pub(crate) $field: $ty,)* _library: libloading::Library }
        impl $name {
            pub(crate) fn load(path: &str) -> $crate::Result<Self> {
                let library = $crate::ffi::dynlib::open_first(&[path])?;
                // SAFETY: typed signatures match the OS ABI; the library outlives pointers.
                $(let $field = unsafe { $crate::ffi::dynlib::resolve_required::<$ty>(&library, concat!($symbol, "\0").as_bytes(), path) }?;)*
                Ok(Self { $($field,)* _library: library })
            }
        }
    }
}
#[allow(unused_imports)] // Used by the Apple Silicon module only.
pub(crate) use dynamic_api;

dynamic_api!(KitApi {
    matching: "IOServiceMatching": unsafe extern "C" fn(*const std::ffi::c_char) -> Ref,
    services: "IOServiceGetMatchingServices": unsafe extern "C" fn(u32, Ref, *mut u32) -> i32,
    next: "IOIteratorNext": unsafe extern "C" fn(u32) -> u32,
    release: "IOObjectRelease": unsafe extern "C" fn(u32) -> i32,
    entry_name: "IORegistryEntryGetName": unsafe extern "C" fn(u32, *mut std::ffi::c_char) -> i32,
    class_name: "IOObjectGetClass": unsafe extern "C" fn(u32, *mut std::ffi::c_char) -> i32,
    properties: "IORegistryEntryCreateCFProperties": unsafe extern "C" fn(u32, *mut Ref, Ref, u32) -> i32,
    property: "IORegistryEntryCreateCFProperty": unsafe extern "C" fn(u32, Ref, Ref, u32) -> Ref,
    children: "IORegistryEntryGetChildIterator": unsafe extern "C" fn(u32, *const std::ffi::c_char, *mut u32) -> i32,
    parent: "IORegistryEntryGetParentEntry": unsafe extern "C" fn(u32, *const std::ffi::c_char, *mut u32) -> i32,
    open: "IOServiceOpen": unsafe extern "C" fn(u32, u32, u32, *mut u32) -> i32,
    close: "IOServiceClose": unsafe extern "C" fn(u32) -> i32,
    call: "IOConnectCallStructMethod": unsafe extern "C" fn(u32, u32, Ref, usize, *mut c_void, *mut usize) -> i32,
});

impl KitApi {
    /// Visit every registry entry matching an IOService class, with its name
    /// and borrowed properties. Entries are released after each visit.
    pub(crate) fn each_service(&self, class: &CStr, mut visit: impl FnMut(u32, &str, Ref)) {
        self.each_entry(class, |entry| {
            let mut name = [0 as std::ffi::c_char; 128];
            let mut properties = null();
            // SAFETY: valid entry; the properties dictionary follows Create ownership.
            unsafe {
                if (self.entry_name)(entry, name.as_mut_ptr()) == 0
                    && (self.properties)(entry, &mut properties, null(), 0) == 0
                {
                    if let Some(properties) = Owned::new(properties) {
                        visit(
                            entry,
                            &CStr::from_ptr(name.as_ptr()).to_string_lossy(),
                            properties.0,
                        );
                    }
                }
            }
        });
    }

    /// Visit every registry entry matching an IOService class.
    pub(crate) fn each_entry(&self, class: &CStr, mut visit: impl FnMut(u32)) {
        // SAFETY: the matching dictionary is consumed by GetMatchingServices;
        // the iterator and every entry are released.
        unsafe {
            let matching = (self.matching)(class.as_ptr());
            if matching.is_null() {
                return;
            }
            let mut iterator = 0;
            if (self.services)(0, matching, &mut iterator) != 0 {
                return;
            }
            loop {
                let entry = (self.next)(iterator);
                if entry == 0 {
                    break;
                }
                visit(entry);
                (self.release)(entry);
            }
            (self.release)(iterator);
        }
    }

    /// The registry class of an entry (`AGXAcceleratorG16X`, `IntelAccelerator`...).
    pub(crate) fn class_of(&self, entry: u32) -> Option<String> {
        let mut name = [0 as std::ffi::c_char; 128];
        // SAFETY: io_name_t is 128 bytes; the entry is live.
        unsafe {
            ((self.class_name)(entry, name.as_mut_ptr()) == 0)
                .then(|| CStr::from_ptr(name.as_ptr()).to_string_lossy().into_owned())
        }
    }

    /// Selected properties of an entry, each copied on its own so large
    /// unrelated properties are never materialised.
    pub(crate) fn select(&self, entry: u32, keys: &[&str]) -> Plist {
        let mut map = BTreeMap::new();
        for key in keys {
            let Some(name) = cf_string(key) else { continue };
            // SAFETY: valid entry; CreateCFProperty follows Create ownership.
            let value = Owned::new(unsafe { (self.property)(entry, name.0, null(), 0) });
            if let Some(value) = value.and_then(|v| plist(v.0)) {
                map.insert((*key).to_string(), value);
            }
        }
        Plist::Dict(map)
    }

    /// The IOService-plane parent of an entry, released by the caller's visit.
    fn with_parent<T>(&self, entry: u32, visit: impl FnOnce(u32) -> T) -> Option<T> {
        let mut parent = 0;
        // SAFETY: the parent entry is retained by GetParentEntry and released here.
        unsafe {
            if (self.parent)(entry, c"IOService".as_ptr(), &mut parent) != 0 || parent == 0 {
                return None;
            }
            let out = visit(parent);
            (self.release)(parent);
            Some(out)
        }
    }

    /// Visit the IOService-plane children of an entry.
    fn each_child(&self, entry: u32, mut visit: impl FnMut(u32)) {
        let mut iterator = 0;
        // SAFETY: the iterator and each child are released.
        unsafe {
            if (self.children)(entry, c"IOService".as_ptr(), &mut iterator) != 0 {
                return;
            }
            loop {
                let child = (self.next)(iterator);
                if child == 0 {
                    break;
                }
                visit(child);
                (self.release)(child);
            }
            (self.release)(iterator);
        }
    }
}

pub(crate) fn sysctl(name: &CStr) -> Option<Vec<u8>> {
    let mut len = 0;
    // SAFETY: sysctlbyname first obtains length, then writes into an allocated buffer.
    unsafe {
        if libc::sysctlbyname(name.as_ptr(), null_mut(), &mut len, null_mut(), 0) != 0 || len > 4096
        {
            return None;
        }
        let mut buf = vec![0; len];
        if libc::sysctlbyname(
            name.as_ptr(),
            buf.as_mut_ptr().cast(),
            &mut len,
            null_mut(),
            0,
        ) != 0
        {
            return None;
        }
        buf.truncate(len);
        Some(buf)
    }
}
pub(crate) fn sys_string(name: &CStr) -> Option<String> {
    let buf = sysctl(name)?;
    Some(
        String::from_utf8_lossy(&buf)
            .trim_end_matches('\0')
            .to_owned(),
    )
}
pub(crate) fn sys_u32(name: &CStr) -> Option<u32> {
    Some(u32::from_ne_bytes(sysctl(name)?.try_into().ok()?))
}
pub(crate) fn sys_u64(name: &CStr) -> Option<u64> {
    Some(u64::from_ne_bytes(sysctl(name)?.try_into().ok()?))
}

/// The macOS release and build, e.g. `26.5.1 (25F71)`. GPU drivers ship with
/// the OS, so this is the driver version.
pub(crate) fn os_version() -> Option<String> {
    let product = sys_string(c"kern.osproductversion").filter(|s| !s.is_empty())?;
    Some(
        match sys_string(c"kern.osversion").filter(|s| !s.is_empty()) {
            Some(build) => format!("{product} ({build})"),
            None => product,
        },
    )
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct KeyInfo {
    size: u32,
    kind: u32,
    attributes: u8,
}
#[repr(C)]
#[derive(Default)]
struct SmcData {
    key: u32,
    version: [u8; 6],
    limits: [u32; 4],
    info: KeyInfo,
    result: u8,
    status: u8,
    command: u8,
    value: u32,
    bytes: [u8; 32],
}

struct FanKeys {
    current: KeyInfo,
    min: Option<KeyInfo>,
    max: Option<KeyInfo>,
}

/// One read of the SMC sensors chosen at startup.
#[derive(Debug, Default)]
pub(crate) struct SmcReadings {
    pub temperatures: Vec<(String, f32, SensorRole)>,
    /// Whole-system power (`PSTR`), when the Mac reports it.
    pub system_power_watts: Option<f32>,
    pub fans: Vec<FanReading>,
}

impl SmcReadings {
    /// Mean temperature of the sensors with a role.
    pub(crate) fn average(&self, role: impl Fn(SensorRole) -> bool) -> Option<f32> {
        let (sum, n) = self
            .temperatures
            .iter()
            .filter(|(_, _, r)| role(*r))
            .fold((0.0, 0u32), |(s, n), (_, v, _)| (s + v, n + 1));
        (n > 0).then(|| sum / n as f32)
    }

    /// Mean fan speed as a percentage of each fan's maximum.
    pub(crate) fn fan_percent(&self) -> Option<f32> {
        let values: Vec<f32> = self.fans.iter().filter_map(FanReading::percent).collect();
        (!values.is_empty()).then(|| values.iter().sum::<f32>() / values.len() as f32)
    }
}

/// Read-only System Management Controller connection.
pub(crate) struct Smc {
    conn: u32,
    api: KitApi,
    sensors: Vec<(String, KeyInfo, SensorRole)>,
    power: Option<KeyInfo>,
    fans: Vec<FanKeys>,
}

impl Smc {
    pub(crate) fn new() -> Option<Self> {
        let api = KitApi::load(IOKIT).ok()?;
        let mut conn = 0;
        api.each_service(c"AppleSMC", |entry, name, _| {
            if conn == 0 && (name == "AppleSMCKeysEndpoint" || name == "AppleSMC") {
                // SAFETY: valid registry entry; connection is owned until Drop.
                #[allow(deprecated)]
                unsafe {
                    (api.open)(entry, libc::mach_task_self(), 0, &mut conn);
                }
            }
        });
        if conn == 0 {
            return None;
        }
        let mut smc = Self {
            conn,
            api,
            sensors: vec![],
            power: None,
            fans: vec![],
        };
        let count = smc.read("#KEY", smc.info("#KEY")?)?;
        let count = u32::from_be_bytes(count[..4].try_into().ok()?).min(16384);
        for i in 0..count {
            let Some(result) = smc.call(SmcData {
                command: 8,
                value: i,
                ..Default::default()
            }) else {
                continue;
            };
            let bytes = result.key.to_be_bytes();
            let Ok(key) = std::str::from_utf8(&bytes) else {
                continue;
            };
            if key == "PSTR" {
                smc.power = smc.info(key).filter(|i| decodable(*i));
            } else if let Some(role) = sensor_role(key) {
                if let Some(info) = smc.info(key).filter(|i| decodable(*i)) {
                    smc.sensors.push((key.into(), info, role));
                }
            }
        }
        let fans = smc
            .info("FNum")
            .and_then(|i| Some((i, smc.read("FNum", i)?)))
            .and_then(|(i, b)| smc_value(&i.kind.to_be_bytes(), &b[..(i.size as usize).min(32)]))
            .map_or(0, |n| (n as u32).min(8));
        for n in 0..fans {
            let info = |suffix: &str| smc.info(&format!("F{n}{suffix}")).filter(|i| decodable(*i));
            if let Some(current) = info("Ac") {
                let keys = FanKeys {
                    current,
                    min: info("Mn"),
                    max: info("Mx"),
                };
                smc.fans.push(keys);
            }
        }
        Some(smc)
    }

    /// Whether any temperature sensor was found.
    pub(crate) fn has_temperatures(&self) -> bool {
        !self.sensors.is_empty()
    }

    fn call(&self, request: SmcData) -> Option<SmcData> {
        let mut output = SmcData::default();
        let mut len = size_of::<SmcData>();
        // SAFETY: repr(C) SMC ABI buffers with exact sizes; method 2 performs read requests only.
        let result = unsafe {
            (self.api.call)(
                self.conn,
                2,
                (&request as *const SmcData).cast(),
                len,
                (&mut output as *mut SmcData).cast(),
                &mut len,
            )
        };
        (result == 0 && len == size_of::<SmcData>() && output.result == 0).then_some(output)
    }

    fn info(&self, key: &str) -> Option<KeyInfo> {
        Some(
            self.call(SmcData {
                key: u32::from_be_bytes(key.as_bytes().try_into().ok()?),
                command: 9,
                ..Default::default()
            })?
            .info,
        )
    }

    fn read(&self, key: &str, info: KeyInfo) -> Option<[u8; 32]> {
        Some(
            self.call(SmcData {
                key: u32::from_be_bytes(key.as_bytes().try_into().ok()?),
                command: 5,
                info,
                ..Default::default()
            })?
            .bytes,
        )
    }

    fn value(&self, key: &str, info: KeyInfo) -> Option<f32> {
        let bytes = self.read(key, info)?;
        smc_value(
            &info.kind.to_be_bytes(),
            &bytes[..(info.size as usize).min(32)],
        )
    }

    pub(crate) fn refresh(&self) -> SmcReadings {
        let mut out = SmcReadings {
            system_power_watts: self
                .power
                .and_then(|i| self.value("PSTR", i))
                .filter(|w| *w >= 0.0),
            ..Default::default()
        };
        for (name, info, role) in &self.sensors {
            if let Some(v) = self.value(name, *info).filter(|v| *v > 0.0 && *v <= 150.0) {
                out.temperatures.push((name.clone(), v, *role));
            }
        }
        for (n, fan) in self.fans.iter().enumerate() {
            let rpm = self
                .value(&format!("F{n}Ac"), fan.current)
                .filter(|v| (0.0..100_000.0).contains(v));
            let Some(rpm) = rpm else { continue };
            let limit = |k: Option<KeyInfo>, suffix: &str| {
                k.and_then(|i| self.value(&format!("F{n}{suffix}"), i))
                    .filter(|v| *v > 0.0 && *v < 100_000.0)
            };
            out.fans.push(FanReading {
                name: format!("fan{n}"),
                rpm,
                min_rpm: limit(fan.min, "Mn"),
                max_rpm: limit(fan.max, "Mx"),
            });
        }
        out
    }
}

/// Sizes and types [`smc_value`] can decode.
fn decodable(info: KeyInfo) -> bool {
    (1..=32).contains(&info.size)
        && smc_value(&info.kind.to_be_bytes(), &[0u8; 32][..info.size as usize]).is_some()
}

impl Drop for Smc {
    fn drop(&mut self) {
        // SAFETY: connection obtained from IOServiceOpen, closed exactly once.
        unsafe {
            (self.api.close)(self.conn);
        }
    }
}

/// One GPU as its driver reports it.
#[derive(Debug, Clone, Default)]
pub(crate) struct Accelerator {
    pub info: AcceleratorInfo,
    pub stats: DriverStats,
    pub clients: Vec<ClientUsage>,
}

/// Reads `IOAccelerator` services: the statistics every macOS GPU driver
/// (Apple AGX, AMD, Intel) publishes, and its per-process user clients.
pub(crate) struct AccelReader {
    kit: KitApi,
}

impl AccelReader {
    pub(crate) fn new() -> Option<Self> {
        Some(Self {
            kit: KitApi::load(IOKIT).ok()?,
        })
    }

    /// Every accelerator, in registry order. Clients are read only when asked.
    pub(crate) fn read(&self, clients: bool) -> Vec<Accelerator> {
        let mut out = Vec::new();
        self.kit.each_entry(c"IOAccelerator", |entry| {
            let class = self.kit.class_of(entry).unwrap_or_default();
            let props = self
                .kit
                .select(entry, &["PerformanceStatistics", "model", "gpu-core-count"]);
            let pci = self
                .kit
                .with_parent(entry, |p| {
                    self.kit.select(p, &["vendor-id", "model", "pcidebug"])
                })
                .filter(|p| p.get("vendor-id").is_some());
            let mut accel = Accelerator {
                info: parse_accelerator(&class, &props, pci.as_ref()),
                stats: props
                    .get("PerformanceStatistics")
                    .map(parse_performance_statistics)
                    .unwrap_or_default(),
                clients: Vec::new(),
            };
            if clients {
                self.kit.each_child(entry, |child| {
                    let props = self.kit.select(child, &["IOUserClientCreator", "AppUsage"]);
                    if let Some(c) = parse_user_client(&props) {
                        accel.clients.push(c);
                    }
                });
            }
            out.push(accel);
        });
        out
    }
}
