//! A background sampler thread that owns native handles and publishes
//! immutable snapshots. Readers only clone an `Arc`; they never call native
//! APIs or wait for a sample.

use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::{GpuError, Result};

type Slot<T> = Arc<Mutex<Option<(Instant, Arc<T>)>>>;

pub(crate) struct Sampler<T> {
    latest: Slot<T>,
    stop: mpsc::Sender<()>,
    thread: Option<JoinHandle<()>>,
}

impl<T: Send + Sync + 'static> Sampler<T> {
    /// Start a thread named `name`. `init` runs on that thread and builds the
    /// native state plus whatever the caller needs back (identity); its error
    /// is returned here. `sample` then runs once per `interval`.
    pub(crate) fn start<S, I>(
        name: &str,
        interval: Duration,
        init: impl FnOnce() -> Result<(S, I)> + Send + 'static,
        mut sample: impl FnMut(&mut S) -> T + Send + 'static,
    ) -> Result<(Self, I)>
    where
        I: Send + 'static,
    {
        let latest: Slot<T> = Arc::new(Mutex::new(None));
        let shared = Arc::clone(&latest);
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let (stop, stopping) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                let mut state = match init() {
                    Ok((state, info)) => {
                        let _ = ready_tx.send(Ok(info));
                        state
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                loop {
                    let started = Instant::now();
                    let value = sample(&mut state);
                    if let Ok(mut slot) = shared.lock() {
                        *slot = Some((Instant::now(), Arc::new(value)));
                    }
                    // Interruptible wait; shutdown never waits for a full interval.
                    let remaining = interval.saturating_sub(started.elapsed());
                    if !matches!(
                        stopping.recv_timeout(remaining),
                        Err(mpsc::RecvTimeoutError::Timeout)
                    ) {
                        break;
                    }
                }
            })
            .map_err(|e| GpuError::InitializationFailed(e.to_string()))?;
        let mut sampler = Self {
            latest,
            stop,
            thread: Some(thread),
        };
        match ready_rx.recv() {
            Ok(Ok(info)) => Ok((sampler, info)),
            Ok(Err(e)) => {
                sampler.join();
                Err(e)
            }
            Err(e) => {
                sampler.join();
                Err(GpuError::InitializationFailed(e.to_string()))
            }
        }
    }

    /// The newest sample, unless it is older than `max_age`.
    pub(crate) fn latest(&self, max_age: Duration) -> Option<Arc<T>> {
        let slot = self.latest.lock().ok()?;
        slot.as_ref()
            .filter(|(time, _)| time.elapsed() < max_age)
            .map(|(_, value)| Arc::clone(value))
    }

    /// Block for at most `timeout` until a sample newer than `after` exists.
    pub(crate) fn wait_newer(&self, after: Instant, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let fresh = self
                .latest
                .lock()
                .ok()
                .and_then(|s| s.as_ref().map(|(t, _)| *t > after))
                .unwrap_or(false);
            if fresh {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn join(&mut self) {
        let _ = self.stop.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl<T> Drop for Sampler<T> {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
