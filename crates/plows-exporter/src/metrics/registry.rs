//! Global Prometheus registry.

use std::sync::{RwLock, RwLockWriteGuard};

use once_cell::sync::Lazy;
use prometheus::{proto::MetricFamily, Registry};

/// Global Prometheus registry shared across the application.
pub static REGISTRY: Lazy<Registry> = Lazy::new(Registry::new);

/// Held for writing while a collection updates its gauges and for reading
/// while a scrape gathers them. Gauges are updated one at a time, so without
/// it a scrape could mix two collections (used and free memory that do not add
/// up) or miss series that an update removes and adds again.
static PUBLISH: RwLock<()> = RwLock::new(());

/// Start publishing a collection: no scrape gathers until the guard is dropped.
/// Hold it for gauge updates only, never while reading devices.
pub fn publish() -> RwLockWriteGuard<'static, ()> {
    PUBLISH.write().unwrap_or_else(|e| e.into_inner())
}

/// Every registered metric, with each collection either whole or not yet there.
pub fn gather() -> Vec<MetricFamily> {
    let _complete = PUBLISH.read().unwrap_or_else(|e| e.into_inner());
    REGISTRY.gather()
}
