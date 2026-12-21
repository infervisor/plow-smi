//! Process occupancy information for GPUs that expose it (NVML, amdgpu, macOS).

/// A process consuming GPU resources.
#[derive(Debug, Clone, PartialEq)]
pub struct GpuProcessInfo {
    /// Host process ID.
    pub pid: u32,
    /// Zero-based device index within the backend that reported the process.
    pub gpu_index: u32,
    /// GPU memory used by this process in bytes. `None` when the driver does
    /// not attribute memory per process (macOS, TPU), never a made-up 0.
    pub gpu_memory_bytes: Option<u64>,
    /// Share of the device's time spent on this process's work since the last
    /// sample, in percent (0–100), when the driver reports GPU time per process.
    pub gpu_utilization: Option<f32>,
    /// `"C"` (compute), `"G"` (graphics), or `"C+G"`.
    pub process_type: String,
}
