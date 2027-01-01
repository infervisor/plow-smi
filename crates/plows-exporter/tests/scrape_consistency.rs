//! A scrape that lands during an update must see the whole previous collection
//! or the whole next one, never a mix. In its own test binary because the
//! metrics are process-wide.
#![cfg(feature = "gpu")]

use std::sync::atomic::{AtomicBool, Ordering};

use plows_exporter::collector::GpuSnapshot;
use plows_exporter::exporter::prometheus::metrics_handler;
use plows_exporter::metrics::gpu_metrics::update_gpu_metrics;

const DEVICES: usize = 16;
const TOTAL: u64 = 1_000;

fn snapshots(used: u64) -> Vec<GpuSnapshot> {
    (0..DEVICES as u32)
        .map(|i| {
            let mut s = GpuSnapshot::new(
                i,
                "aws",
                "host".into(),
                "AWS Trainium2".into(),
                format!("NEURON-{i}"),
            );
            s.memory_total_bytes = Some(TOTAL);
            s.memory_used_bytes = Some(used);
            s.memory_free_bytes = Some(TOTAL - used);
            s.state = Some("live");
            s
        })
        .collect()
}

/// The values of every series of `metric`, in `gpu_index` label order.
fn values(text: &str, metric: &str) -> Vec<u64> {
    text.lines()
        .filter(|l| {
            l.strip_prefix(metric)
                .is_some_and(|rest| rest.starts_with('{'))
        })
        .map(|l| l.rsplit(' ').next().unwrap().parse().unwrap())
        .collect()
}

/// Stops the writer when the test body ends, also by a panic: the scope waits
/// for its threads before it lets a panic through.
struct StopOnDrop<'a>(&'a AtomicBool);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

#[test]
fn a_scrape_during_an_update_is_complete_and_consistent() {
    update_gpu_metrics(&snapshots(0));
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let _stop = StopOnDrop(&stop);
        scope.spawn(|| {
            let mut used = 0;
            while !stop.load(Ordering::Relaxed) {
                used = (used + 1) % TOTAL;
                update_gpu_metrics(&snapshots(used));
            }
        });
        let rt = tokio::runtime::Runtime::new().unwrap();
        let bad = (0..1_000).find_map(|_| {
            let text = rt.block_on(async {
                let body = metrics_handler().await.into_body();
                let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
                String::from_utf8(bytes.to_vec()).unwrap()
            });
            let states = values(&text, "gpu_telemetry_state").len();
            let used = values(&text, "gpu_memory_used_bytes");
            let free = values(&text, "gpu_memory_free_bytes");
            let whole = states == DEVICES
                && used.len() == DEVICES
                && free.len() == DEVICES
                && used.iter().all(|u| *u == used[0])
                && free.iter().all(|f| *f == TOTAL - used[0]);
            (!whole).then(|| format!("{states} states, used {used:?}, free {free:?}"))
        });
        assert_eq!(bad, None, "a scrape saw a half-finished update");
    });
}
