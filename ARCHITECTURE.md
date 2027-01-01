# Architecture

Plow SMI is a Cargo workspace centered on a single GPU abstraction crate that loads vendor libraries at runtime, or reads the kernel driver directly where it publishes everything (AMD).

## High-level layout

```mermaid
flowchart TB
  subgraph apps [Applications]
    CLI[plows-cli / plow-smi]
    EXP[plows-exporter]
    TOP[plows-top]
    CTL[plows-ctl]
  end

  subgraph core [Shared]
    GPU[plows-gpu]
  end

  subgraph so [Runtime shared libraries]
    NVML[libnvidia-ml.so.1]
    ZE[libze_loader.so]
    TPU[libtpu.so]
  end

  subgraph kernel [Kernel driver ABI]
    AMDGPU[amdgpu sysfs / KFD / DRM fdinfo]
  end

  CLI --> EXP
  CLI --> TOP
  CLI --> CTL
  EXP --> GPU
  TOP --> EXP
  TOP --> GPU
  CTL --> GPU
  GPU -->|dlopen| NVML
  GPU -->|read/write files| AMDGPU
  GPU -->|dlopen| ZE
  GPU -->|dlopen, once a workload holds a chip| TPU
  GPU -->|read files| PCI[PCI sysfs / proc]
```

## Why runtime loading?

- Compile and CI without CUDA / ROCm / oneAPI SDKs
- Ship one binary for CPU-only and multi-GPU machines
- Fail soft when a vendor `.so` or symbol is missing

`plows-gpu` uses [`libloading`](https://docs.rs/libloading) to `dlopen` candidate sonames, resolves typed function pointers once into an `*Api` struct, and keeps the `Library` handle alive for the backend lifetime.

## `plows-gpu`

```
crates/plows-gpu/src/
  lib.rs
  device.rs          Vendor, GpuDevice
  metrics.rs         GpuBackend trait, DeviceMetrics
  process.rs         GpuProcessInfo
  loader.rs          GpuManager::discover()
  error.rs
  backend/           NvidiaBackend, AmdBackend, IntelBackend
  ffi/               dynlib + NVML / Level Zero ABI
  amdgpu/            amdgpu sysfs + hwmon, KFD topology/process VRAM, DRM fdinfo, pci.ids
  tpu/               TPU chips and generation from PCI sysfs; holders and their libtpu from /proc
  neuron/            AWS Neuron devices and live values from the neuron driver's sysfs; holders from /proc
```

**AWS Neuron without FFI:** the `neuron` driver sums the runtime's per-process
counters into sysfs, so `NeuronBackend` reads identity, per-core busy time,
device memory and temperature from `/sys/devices/virtual/neuron_device`, and
holders from `/proc/<pid>/fd`, with no library and no open of `/dev/neuronN`
(opening one takes a process slot on the device). Reads are synchronous, like
AMD's; utilization is the busy-time rate between refreshes at least 500 ms
apart. Devices and the driver version are read again on each refresh, as the
driver publishes devices one by one and can be loaded or upgraded later; the
exporter and `top` add the backend when its driver appears after startup.
Paths are looked up from candidate lists because the layout differs
between driver releases. The module never opens a file for writing, and a test
checks its source for that.

**TPU:** chips are PCI functions with Google's vendor id, decoded into a
generation without any library, so discovery covers any number of chips and
mixed generations. Live metrics (duty cycle, HBM) only exist inside the
workload's libtpu runtime, which publishes them on localhost; `ffi/libtpu.rs`
reads them through libtpu's monitoring SDK C table (`GetLibtpuSdkApi`).
`TpuBackend` owns a sampler thread like Apple's: it loads libtpu only once a
process holds a chip, prefers the library that process mapped (so SDK and
runtime versions match), and publishes immutable samples for `refresh()`. The
SDK table has no public header; the 12-entry prefix every release shares is
declared, and libtpu-allocated metrics are freed only after their layout is
verified against the values libtpu returned. The module exists only on 64-bit
little-endian glibc targets, the layout Google ships. Values map onto the
chips the reading runtime holds (`metric_targets`, then `per_chip`); when
holders with different chip sets make that ambiguous, nothing is attributed.
The backend never blocks: `try_load` returns at once and
`GpuBackend::wait_ready` lets one-shot callers (`ctl list`) wait for the first
sample. Dropping it waits at most 2 s for the sampler, then detaches it, so a
slow library call cannot hold up a terminal restore.

**AMD without FFI:** NVIDIA's driver is closed, so NVML is the only way in. The
`amdgpu` driver is open and publishes telemetry and controls as sysfs files, which
is what `libamd_smi` reads underneath. `AmdBackend` reads them directly: no
`dlopen`, no `unsafe`, no ROCm. Paths are resolved once at discovery and every
refresh is a handful of small file reads per GPU. All paths sit under a host root
(`PLOWS_HOST_ROOT`, default `/`), which also lets the unit tests run against a
fake sysfs tree.

**Discovery:** try NVIDIA, AMD, Intel, TPU and Neuron independently. Successes stay active together.

**Public surface:**

- Metrics: `utilization`, memory, temperature, power, fan, clocks
- Identity: uuid, model, PCI bus id, serial
- Processes: NVML compute/graphics occupancy; amdgpu KFD + DRM fdinfo
- Control (NVIDIA/AMD): power limit, application clocks, perf level, reset

**Unsafe** driver calls stay in `ffi/`; backend thread-safety implementations are documented alongside their handles. Callers use owned Rust types only.

**Apple Silicon:** `AppleBackend` owns a one-second sampler thread with
thread-confined runtime-loaded IOReport/IOKit handles. `refresh()` reads an
immutable cached snapshot. Optional `DeviceMetrics::soc` reuses `EngineMetrics`
for CPU/NPU/tier telemetry; unified RAM is separate from GPU VRAM. Unsupported
metrics remain absent. See [DESIGN_APPLE_SILICON.md](DESIGN_APPLE_SILICON.md).

## Applications

| App | How it uses `plows-gpu` |
|-----|----------------------|
| **plows-exporter** | `collector::gpu::GpuCollector` → `GpuManager` → `GpuSnapshot` → Prometheus |
| **plows-top** | Same collector via exporter lib; processes from `plows-gpu` |
| **plows-ctl** | `NvidiaBackend` / `AmdBackend` directly for list/info/set |
| **plows-cli** | Thin subcommands over exporter / top / ctl |

## Network collectors (exporter)

Three collectors outside the GPU path, in `collector/{network,wireguard,probe}.rs`
with their Prometheus side in `metrics/*_metrics.rs`:

| Collector | Source | When it reads |
|---|---|---|
| network | `/sys/class/net` (Linux), `NET_RT_IFLIST2` sysctl (macOS) | At scrape time |
| wireguard | `wg show all dump` (parsed; keys dropped) | Own thread, every `--interval` |
| probe | ICMP echo on a ping or raw socket | Own thread, every `--probe-interval-ms` |

They implement `prometheus::core::Collector` directly (`metrics/family.rs`)
instead of using `*Vec` statics. Each scrape builds the families from the
latest reading, so counters are true counters with the kernel's value, and a
vanished interface, peer or target leaves the output. The WireGuard and probe
threads are plain OS threads, so they never occupy the runtime's four blocking
workers. The prober reads the WireGuard snapshot to find peer targets.

## Vendor filter (exporter)

CLI flags `--nvidia`, `--amd`, `--intel`, `--apple`, `--tpu`, `--neuron`, `--all` map to `VendorFilter`.
Filtered discovery probes only selected vendors, avoiding unused sampler threads.

## Adding a vendor

1. `ffi/<vendor>.rs` — ABI + `load()` + symbol table (or a driver-file module like `amdgpu/`)  
2. `backend/<vendor>.rs` — implement `GpuBackend` (+ control if needed)  
3. Register in `GpuManager::discover`  
4. Extend `Vendor` (`#[non_exhaustive]`)  

Public `GpuBackend` / `GpuManager` APIs stay stable.

## What was removed

Former crates **`is-nvidia`** (`nvml-wrapper`) and **`is-amd-ffi`** are gone. All telemetry and control go through **`plows-gpu`** so the workspace has one GPU integration layer. The runtime-loaded AMD SMI path was later replaced by direct `amdgpu` driver reads.

Both exporter binaries call `plows_exporter::server::run`. Blocking OS/driver
collection and Prometheus encoding use a bounded blocking pool, leaving HTTP
and signal handling on a single async thread. System collectors retain sysinfo
state so CPU and network deltas use consecutive samples. Device-series removal
is tracked for GPUs, disks, network interfaces, and temperature sensors.

The standalone control binary delegates to `plows_ctl::cli`; the unified CLI
shares its CPU, capabilities, and apply handlers. Capability discovery never
calls a setter. Contract version 2 reports available control interfaces rather
than claiming that a permission test has succeeded.
