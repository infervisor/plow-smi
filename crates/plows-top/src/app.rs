//! Application state management — rich state for htop-like display.

use std::cell::Cell;
use std::collections::{HashSet, VecDeque};
use std::time::Instant;

use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};

use plows_exporter::collector::system::SystemSnapshot;
use plows_exporter::collector::GpuSnapshot;

use crate::gpu::GpuCollector;
use crate::system::SystemCollector;

/// Maximum history length for sparklines.
const HISTORY_LEN: usize = 120;

/// View tabs the user can switch between.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewTab {
    Overview,
    GpuDetail,
    Processes,
}

/// Which Overview panel ↑/↓ scrolls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverviewFocus {
    Cpu,
    Gpu,
}

/// A unified process entry for the process table.
#[derive(Debug, Clone)]
pub struct ProcessEntry {
    pub pid: u32,
    pub name: String,
    pub cpu_percent: f32,
    pub mem_bytes: u64,
    /// Devices (GPU or TPU indices) the process uses, ascending; empty for
    /// CPU-only processes.
    pub devices: Vec<u32>,
    /// GPU memory used; `None` for CPU-only processes and where the driver
    /// does not attribute memory per process (macOS, TPU).
    pub gpu_mem_bytes: Option<u64>,
    /// Share of device time since the last sample, where the driver reports
    /// GPU time per process (macOS).
    pub gpu_util: Option<f32>,
    /// Process type: "CPU", "C" (compute), "G" (graphics), "C+G".
    pub proc_type: String,
}

/// Application state holding all collected data.
pub struct App {
    gpu_collector: GpuCollector,
    sys_collector: SystemCollector,
    sysinfo: System,

    // --- GPU data ---
    pub gpus: Vec<GpuSnapshot>,
    /// e.g. `nvidia:1 amd:2`
    pub backend_summary: String,
    /// Driver or runtime-library version per vendor, refreshed every tick.
    pub versions: Vec<(&'static str, String)>,
    pub device_count: u32,
    pub selected_gpu: usize,

    // --- System data ---
    pub system: SystemSnapshot,
    pub per_core_usage: Vec<f32>,
    pub cpu_count: usize,

    // --- History ---
    pub cpu_history: VecDeque<f64>,
    pub mem_history: VecDeque<f64>,
    pub gpu_util_history: Vec<VecDeque<f64>>,
    pub mem_util_history: Vec<VecDeque<f64>>,
    pub gpu_temp_history: Vec<VecDeque<f64>>,
    pub gpu_power_history: Vec<VecDeque<f64>>,
    pub net_rx_history: VecDeque<f64>,
    pub net_tx_history: VecDeque<f64>,

    // --- Network rates ---
    pub net_rx_rate: u64,
    pub net_tx_rate: u64,
    last_net_rx: u64,
    last_net_tx: u64,
    last_network_sample: Instant,

    // --- Processes ---
    pub processes: Vec<ProcessEntry>,

    // --- UI state ---
    pub running: bool,
    pub tick_count: u64,
    pub current_tab: ViewTab,
    pub show_help: bool,
    pub scroll_offset: u16,
    pub overview_focus: OverviewFocus,
    /// First visible row of the CPU panel.
    pub cpu_scroll: usize,
    /// Classic per-core bars instead of the compact CPU grid.
    pub cpu_expanded: bool,
    /// Largest useful `cpu_scroll`, recorded by the last draw.
    pub cpu_scroll_max: Cell<usize>,
}

impl App {
    /// Create and initialize the app state.
    pub fn new() -> anyhow::Result<Self> {
        let gpu_collector = GpuCollector::new();
        let sys_collector = SystemCollector::new()?;

        let gpus = gpu_collector.collect();
        let system = sys_collector.collect();
        let device_count = gpu_collector.device_count;
        let backend_summary = gpu_collector.backend_summary.clone();
        let versions = gpu_collector.versions();

        let mut sysinfo = System::new()?;
        sysinfo.refresh_cpu_usage();
        let per_core_usage: Vec<f32> = sysinfo.cpus().iter().map(|c| c.usage()).collect();
        let cpu_count = sysinfo.cpus().len();

        let gpu_util_history = vec![VecDeque::with_capacity(HISTORY_LEN); device_count as usize];
        let mem_util_history = vec![VecDeque::with_capacity(HISTORY_LEN); device_count as usize];
        let gpu_temp_history = vec![VecDeque::with_capacity(HISTORY_LEN); device_count as usize];
        let gpu_power_history = vec![VecDeque::with_capacity(HISTORY_LEN); device_count as usize];

        // Initial network totals
        let (last_net_rx, last_net_tx) =
            system.networks.iter().fold((0u64, 0u64), |(rx, tx), n| {
                (rx + n.total_received_bytes, tx + n.total_transmitted_bytes)
            });

        Ok(Self {
            gpu_collector,
            sys_collector,
            sysinfo,
            gpus,
            system,
            backend_summary,
            versions,
            device_count,
            selected_gpu: 0,
            per_core_usage,
            cpu_count,
            cpu_history: VecDeque::with_capacity(HISTORY_LEN),
            mem_history: VecDeque::with_capacity(HISTORY_LEN),
            gpu_util_history,
            mem_util_history,
            gpu_temp_history,
            gpu_power_history,
            net_rx_history: VecDeque::with_capacity(HISTORY_LEN),
            net_tx_history: VecDeque::with_capacity(HISTORY_LEN),
            net_rx_rate: 0,
            net_tx_rate: 0,
            last_net_rx,
            last_net_tx,
            last_network_sample: Instant::now(),
            processes: Vec::new(),
            running: true,
            tick_count: 0,
            current_tab: ViewTab::Overview,
            show_help: false,
            scroll_offset: 0,
            overview_focus: OverviewFocus::Gpu,
            cpu_scroll: 0,
            cpu_expanded: false,
            cpu_scroll_max: Cell::new(0),
        })
    }

    /// Refresh all metrics.
    pub fn tick(&mut self) {
        self.gpus = self.gpu_collector.collect();
        self.versions = self.gpu_collector.versions();
        self.device_count = self.gpus.len() as u32;
        if self.selected_gpu >= self.gpus.len() && !self.gpus.is_empty() {
            self.selected_gpu = self.gpus.len() - 1;
        }
        self.ensure_gpu_history_len(self.gpus.len());

        self.system = self.sys_collector.collect();
        self.tick_count += 1;

        // Refresh per-core CPU
        self.sysinfo.refresh_cpu_usage();
        self.per_core_usage = self.sysinfo.cpus().iter().map(|c| c.usage()).collect();

        // CPU history
        push_history(&mut self.cpu_history, self.system.cpu_usage_percent);

        // Memory history
        let mem_pct = if self.system.memory_total_bytes > 0 {
            (self.system.memory_used_bytes as f64 / self.system.memory_total_bytes as f64) * 100.0
        } else {
            0.0
        };
        push_history(&mut self.mem_history, mem_pct);

        // Network rates
        let (cur_rx, cur_tx) = self
            .system
            .networks
            .iter()
            .fold((0u64, 0u64), |(rx, tx), n| {
                (rx + n.total_received_bytes, tx + n.total_transmitted_bytes)
            });
        let now = Instant::now();
        let seconds = now.duration_since(self.last_network_sample).as_secs_f64();
        self.net_rx_rate = byte_rate(cur_rx, self.last_net_rx, seconds);
        self.net_tx_rate = byte_rate(cur_tx, self.last_net_tx, seconds);
        self.last_network_sample = now;
        self.last_net_rx = cur_rx;
        self.last_net_tx = cur_tx;

        push_history(
            &mut self.net_rx_history,
            self.net_rx_rate as f64 / 1024.0, // KB/s
        );
        push_history(&mut self.net_tx_history, self.net_tx_rate as f64 / 1024.0);

        // GPU histories
        for (i, gpu) in self.gpus.iter().enumerate() {
            if i < self.gpu_util_history.len() {
                let util = gpu.gpu_utilization_percent.unwrap_or(0) as f64;
                push_history(&mut self.gpu_util_history[i], util);

                // Memory-controller busy where reported, else occupancy (TPU HBM).
                let occupancy = match (gpu.memory_used_bytes, gpu.memory_total_bytes) {
                    (Some(used), Some(total)) if total > 0 => {
                        Some((used as f64 / total as f64 * 100.0) as i64)
                    }
                    _ => None,
                };
                let mem_util = gpu.memory_utilization_percent.or(occupancy).unwrap_or(0) as f64;
                push_history(&mut self.mem_util_history[i], mem_util);

                let temp = gpu.temperature_celsius.unwrap_or(0) as f64;
                push_history(&mut self.gpu_temp_history[i], temp);

                let power_pct =
                    if let (Some(usage), Some(limit)) = (gpu.power_usage_mw, gpu.power_limit_mw) {
                        if limit > 0 {
                            (usage as f64 / limit as f64) * 100.0
                        } else {
                            0.0
                        }
                    } else {
                        0.0
                    };
                push_history(&mut self.gpu_power_history[i], power_pct);
            }
        }
    }

    /// Select next GPU.
    pub fn next_gpu(&mut self) {
        if !self.gpus.is_empty() {
            self.selected_gpu = (self.selected_gpu + 1) % self.gpus.len();
        }
    }

    /// Select previous GPU.
    pub fn prev_gpu(&mut self) {
        if !self.gpus.is_empty() {
            self.selected_gpu = self
                .selected_gpu
                .checked_sub(1)
                .unwrap_or(self.gpus.len() - 1);
        }
    }

    fn ensure_gpu_history_len(&mut self, n: usize) {
        while self.gpu_util_history.len() < n {
            self.gpu_util_history
                .push(VecDeque::with_capacity(HISTORY_LEN));
            self.mem_util_history
                .push(VecDeque::with_capacity(HISTORY_LEN));
            self.gpu_temp_history
                .push(VecDeque::with_capacity(HISTORY_LEN));
            self.gpu_power_history
                .push(VecDeque::with_capacity(HISTORY_LEN));
        }
    }

    /// Switch tab.
    pub fn next_tab(&mut self) {
        self.current_tab = match self.current_tab {
            ViewTab::Overview => ViewTab::GpuDetail,
            ViewTab::GpuDetail => ViewTab::Processes,
            ViewTab::Processes => ViewTab::Overview,
        };
    }

    /// Collect processes (GPU + top system processes).
    pub fn collect_processes(&mut self) {
        let mut entries = Vec::new();

        // GPU processes
        let gpu_procs = self.gpu_collector.collect_processes();
        let gpu_pids: HashSet<u32> = gpu_procs.iter().map(|p| p.pid).collect();

        // Refresh sysinfo processes for the GPU pids to get names/cpu/mem
        self.sysinfo.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing()
                .without_tasks()
                .with_cpu()
                .with_memory(),
        );

        // One row per process: a workload spread over eight chips lists
        // them together (`0-7`) instead of filling eight rows.
        for gp in &gpu_procs {
            if let Some(e) = entries
                .iter_mut()
                .find(|e: &&mut ProcessEntry| e.pid == gp.pid)
            {
                e.devices.push(gp.gpu_index);
                e.gpu_mem_bytes = match (e.gpu_mem_bytes, gp.gpu_memory_bytes) {
                    (Some(a), Some(b)) => Some(a + b),
                    (a, b) => a.or(b),
                };
                e.gpu_util = match (e.gpu_util, gp.gpu_utilization) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    (a, b) => a.or(b),
                };
                if e.proc_type != gp.process_type {
                    e.proc_type = "C+G".into();
                }
                continue;
            }
            let (name, cpu, mem) = if let Some(proc) = self.sysinfo.process(Pid::from_u32(gp.pid)) {
                (
                    proc.name().to_string_lossy().to_string(),
                    proc.cpu_usage(),
                    proc.memory(),
                )
            } else {
                (format!("pid:{}", gp.pid), 0.0, 0)
            };

            entries.push(ProcessEntry {
                pid: gp.pid,
                name,
                cpu_percent: cpu,
                mem_bytes: mem,
                devices: vec![gp.gpu_index],
                gpu_mem_bytes: gp.gpu_memory_bytes,
                gpu_util: gp.gpu_utilization,
                proc_type: gp.process_type.clone(),
            });
        }
        for e in &mut entries {
            e.devices.sort_unstable();
            e.devices.dedup();
        }

        // Top CPU processes (sorted by CPU%, top 30 non-GPU)
        let mut sys_procs: Vec<_> = self
            .sysinfo
            .processes()
            .iter()
            .filter(|(pid, _)| !gpu_pids.contains(&pid.as_u32()))
            .collect();
        if sys_procs.len() > 30 {
            sys_procs.select_nth_unstable_by(30, |(_, a), (_, b)| {
                b.cpu_usage().total_cmp(&a.cpu_usage())
            });
            sys_procs.truncate(30);
        }
        // Allocate names only for the entries that will actually be displayed.
        entries.extend(sys_procs.into_iter().map(|(pid, proc)| ProcessEntry {
            pid: pid.as_u32(),
            name: proc.name().to_string_lossy().into_owned(),
            cpu_percent: proc.cpu_usage(),
            mem_bytes: proc.memory(),
            devices: Vec::new(),
            gpu_mem_bytes: None,
            gpu_util: None,
            proc_type: "CPU".into(),
        }));

        // Sort final list: GPU processes at top (by GPU memory, then GPU share),
        // then CPU processes (by CPU%).
        entries.sort_by(|a, b| {
            // GPU processes first
            match (!a.devices.is_empty(), !b.devices.is_empty()) {
                (true, false) => std::cmp::Ordering::Less,
                (false, true) => std::cmp::Ordering::Greater,
                (true, true) => b.gpu_mem_bytes.cmp(&a.gpu_mem_bytes).then_with(|| {
                    b.gpu_util
                        .unwrap_or(0.0)
                        .total_cmp(&a.gpu_util.unwrap_or(0.0))
                }),
                (false, false) => b
                    .cpu_percent
                    .partial_cmp(&a.cpu_percent)
                    .unwrap_or(std::cmp::Ordering::Equal),
            }
        });

        self.processes = entries;
    }

    /// Toggle help overlay.
    pub fn toggle_help(&mut self) {
        self.show_help = !self.show_help;
    }

    pub fn scroll_up(&mut self) {
        self.scroll_offset = self.scroll_offset.saturating_sub(1);
    }

    pub fn scroll_down(&mut self) {
        self.scroll_offset = self.scroll_offset.saturating_add(1);
    }

    /// Scroll the focused Overview panel by `delta` rows (GPU panel: by GPU).
    pub fn scroll_overview(&mut self, delta: isize) {
        match self.overview_focus {
            OverviewFocus::Cpu => {
                self.cpu_scroll = self
                    .cpu_scroll
                    .min(self.cpu_scroll_max.get())
                    .saturating_add_signed(delta)
                    .min(self.cpu_scroll_max.get());
            }
            OverviewFocus::Gpu if !self.gpus.is_empty() => {
                self.selected_gpu = self
                    .selected_gpu
                    .saturating_add_signed(delta)
                    .min(self.gpus.len() - 1);
            }
            OverviewFocus::Gpu => {}
        }
    }

    pub fn quit(&mut self) {
        self.running = false;
    }
}

/// Push a value to a history deque, evicting old entries.
fn push_history(deque: &mut VecDeque<f64>, value: f64) {
    if deque.len() >= HISTORY_LEN {
        deque.pop_front();
    }
    deque.push_back(value);
}

fn byte_rate(current: u64, previous: u64, seconds: f64) -> u64 {
    if seconds > 0.0 {
        (current.saturating_sub(previous) as f64 / seconds) as u64
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn network_rates_use_elapsed_time_and_handle_resets() {
        assert_eq!(byte_rate(3000, 1000, 2.0), 1000);
        assert_eq!(byte_rate(3000, 1000, 0.5), 4000);
        assert_eq!(byte_rate(0, 1000, 1.0), 0);
        assert_eq!(byte_rate(1000, 0, 0.0), 0);
    }
}
