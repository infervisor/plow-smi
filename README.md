# Plow SMI

[![License](https://img.shields.io/badge/License-Apache%202.0-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-2021-orange.svg?logo=rust&logoColor=white)](https://www.rust-lang.org/)
[![Nix](https://img.shields.io/badge/Nix-flakes-5277C3.svg?logo=nixos&logoColor=white)](https://nixos.org/)
[![Infervisor](https://img.shields.io/badge/by-Infervisor-111111.svg)](https://infervisor.ai)

Plow SMI is GPU observability and control for heterogeneous compute — NVIDIA,
AMD, Intel, Apple Silicon, Google Cloud TPU and AWS Neuron (Trainium,
Inferentia) — in one Rust workspace.

No GPU SDKs are required at compile time. NVIDIA NVML, Intel Level Zero and
Google's `libtpu` are loaded at runtime with `dlopen`; AMD telemetry and control
come directly from the `amdgpu` kernel driver (sysfs, hwmon, KFD, DRM fdinfo),
so ROCm is not needed. AWS Neuron telemetry comes from the `neuron` kernel
driver's sysfs, with no Neuron runtime library. Apple Silicon telemetry uses macOS system frameworks and
no `sudo`. Vendor libraries that are missing are logged and skipped, so one
binary also runs on CPU-only hosts and enables GPUs automatically when drivers
are present.

<p align="center">
  <img src="assets/plows-top-demo.gif" alt="Plow SMI terminal monitor demo" width="900">
</p>

## Highlights

- **Multi-vendor telemetry:** NVIDIA, AMD, Intel, Apple Silicon, Google Cloud TPU, AWS Neuron and host system metrics, with multiple vendors active at once.
- **Prometheus exporter:** `/metrics` endpoint, per-device labels, network interface counters, WireGuard peer health and ICMP loss/RTT probes.
- **Terminal monitor:** interactive GPU, CPU, memory and process dashboard with live charts and an adaptive layout.
- **Control plane:** power limits, application clocks, performance levels and CPU frequency controls for NVIDIA, AMD and Linux cpufreq, plus profiles and capability discovery.
- **Single unified CLI or standalone binaries:** use `plow-smi` for everything, or build and deploy `plows-top`, `plows-exporter` and `plows-ctl` individually.
- **Small dependency surface:** vendor libraries are optional runtime dependencies, never link-time dependencies.

## Quick start

Build from source (Rust 2021; no GPU or vendor SDK required):

```bash
git clone https://github.com/infervisor/plow-smi.git
cd plow-smi
cargo build --release
```

Common commands:

| Task | Command |
|------|---------|
| Terminal monitor | `./target/release/plow-smi` or `./target/release/plows-top` |
| Prometheus exporter | `./target/release/plow-smi export --all` or `./target/release/plows-exporter --all` |
| List GPUs | `./target/release/plow-smi ctl list` or `./target/release/plows-ctl list` |
| Inspect capabilities | `./target/release/plows-ctl capabilities --format json` |
| Apple Silicon telemetry | `./target/release/plow-smi ctl apple-info --format json` |

The exporter listens on `http://0.0.0.0:9835/metrics` by default. For local use,
bind it to loopback with `--bind 127.0.0.1`.

Development examples:

```bash
cargo run -p plows-gpu --example discover
cargo run -p plows-exporter -- --nvidia --system
cargo test --workspace --all-features
```

## Binaries and crates

| Crate | Binary | Role |
|-------|--------|------|
| `plows-cli` | `plow-smi` | Unified CLI and default entry point; `export`, `top` and `ctl` subcommands |
| `plows-gpu` | — | Shared GPU library: discovery, metrics, processes, power/clock control |
| `plows-top` | `plows-top` | Interactive terminal GPU and system monitor |
| `plows-exporter` | `plows-exporter` | Prometheus `/metrics` HTTP server |
| `plows-ctl` | `plows-ctl` | GPU/CPU list, info, control, capabilities and profile apply |

`plow-smi` with no subcommand opens the terminal monitor. Its `ctl` subcommand
also accepts the legacy flat spellings such as `plow-smi ctl nvidia-list` and
`plow-smi ctl apple-info`.

See [ARCHITECTURE.md](ARCHITECTURE.md) for the workspace design.

## Terminal monitor

`plow-smi top` (or `plows-top`) is an htop-style monitor for GPUs and the host:

- **Overview, Device Detail and Processes** tabs.
- CPU utilization graph, per-core bars/heatmap, memory, swap and load.
- GPU utilization, memory, temperature, power, clocks, fan and history charts.
- Per-process GPU and CPU usage; accelerator users are listed first.

The layout adapts to available space: the CPU panel summarizes cores as bars,
compact cells or a one-character heat map depending on width; the memory panel
fits its available rows; each GPU or TPU gets three lines (one when space is
short); history charts take up to ten rows; remaining space shows top
processes. On small terminals charts collapse first and the CPU grid scrolls,
so every device stays visible.

| Key | Action |
|-----|--------|
| `q`, `Esc` | Quit |
| `Tab`, `1`–`3` | Switch Overview / Device Detail / Processes |
| `←` / `→`, `h` / `l` | Select previous / next GPU |
| `r` | Refresh |
| `?` | Help |
| `j` / `k`, arrow keys | Scroll |
| `PageUp` / `PageDown` | Scroll page |
| `c`, `g` | Focus CPU / GPU panel |
| `e` | Expand full per-core CPU bars or compact view |

## Prometheus exporter

`plows-exporter` and `plow-smi export` run the same HTTP server. It exposes
`/metrics`, `/health` and `/healthz`; defaults are port `9835`, bind
`0.0.0.0`, and collection interval `5` seconds.

```bash
# GPU + system metrics on loopback
plows-exporter --nvidia --system --network --bind 127.0.0.1

# All collectors, including interface counters and WireGuard
sudo plows-exporter --all

# Probes send traffic, so they are opt-in
sudo plows-exporter --all --probe 10.100.0.1 --probe-wireguard-peers
```

With no collector flags, the exporter enables every collector except probes.
Use `--nvidia`, `--amd`, `--intel`, `--apple`, `--system`, `--tpu`,
`--neuron`, `--network`, `--wireguard` or `--all` to choose explicitly; when choosing
specific collectors, add `--network` to include interface counters. `--all`
includes network and WireGuard but never probes. Probes run only with
`--probe <IPV4>` (repeatable) or `--probe-wireguard-peers`;
`--probe-interval-ms` controls their interval (default `1000`, range
200–60000).

### Network, WireGuard and probes

- **Interface counters** (Linux/macOS): absolute kernel byte, packet, error and drop counters plus link state; `plower0`, `inferos*`, macOS `utun*` and physical interfaces are included by default. `--network-include <GLOB>` includes normally skipped interfaces such as `lo`, `veth*`, `docker*` and `br-*`.
- **WireGuard:** reads `wg show all dump` (requires `wireguard-tools`). Needs `CAP_NET_ADMIN` (root, or the NixOS module's `wireguard` option). Private/preshared keys and peer endpoint addresses are never exported.
- **Probes**: one ICMP echo per target every probe interval. Uses a ping socket when permitted, otherwise a raw socket (`CAP_NET_RAW`). Up to 256 targets.

Metric names, labels and example PromQL are documented in
[crates/plows-exporter/README.md](crates/plows-exporter/README.md). The bundled
Grafana dashboard is [dashboards/gpu-system-overview.json](dashboards/gpu-system-overview.json).

### Collection behavior

Both exporter entry points share one server implementation, accepting
`--interval` (positive integer), IPv4/IPv6 `--bind`, and handling SIGINT/SIGTERM
gracefully. The server uses one async thread and at most four blocking workers.
CPU, memory, network and GPU counters refresh on each collection; process
counts, disks and system temperature sensors refresh at most once per five
seconds. Apple SoC telemetry keeps its independent one-second sampler, and the
TUI refreshes its process table only while the Processes tab is visible.

## Power and clock control

`plows-ctl` (or `plow-smi ctl`) lists devices, reads telemetry and applies
control changes. Most set operations require root.

```bash
plows-ctl list
plows-ctl capabilities --format json
plows-ctl intel info 0
plows-ctl nvidia supported-clocks 0

sudo plows-ctl nvidia set-power-limit 0 --watts 100
sudo plows-ctl nvidia set-clocks 0 --graphics 2100 --mem 8000
sudo plows-ctl nvidia set-perf 0 --level high
sudo plows-ctl nvidia reset 0

sudo plows-ctl amd set-power-limit 0 --watts 180
sudo plows-ctl amd set-perf 0 --level high
sudo plows-ctl amd reset 0

sudo plows-ctl cpu set-governor performance
sudo plows-ctl cpu set-max-freq 3000000
sudo plows-ctl cpu set-epp balance_power
```

### Profiles and apply

`apply` reads JSON from stdin and supports named profiles (`performance`,
`balanced`, `power-saving`) or explicit settings. Run with `--dry-run` to
resolve, validate and diff without writing anything.

```bash
printf '%s\n' '{"profile":"balanced"}' | plows-ctl apply --dry-run
printf '%s\n' '{"settings":{"cpu":{"governor":"schedutil"},"gpus":{"0":{"power_limit_w":250}}}}' | sudo plows-ctl apply
```

`capabilities` reports what this host can control and exactly what each profile
resolves to here. Apply exit codes: `0` — all settings applied or already
applied, `2` — partially applied, `1` — nothing done.

### Control contract

Control JSON uses **contract version 2**:

- `capabilities` and `apply --dry-run` are read-only.
- `power_limit_settable` means a setter and usable limit queries are available; write permission is checked only during an actual apply.
- Missing list telemetry is `null` in JSON and `N/A` in text.
- `SystemCollector::new()` is fallible with sysinfo 0.40; library callers must handle the error.
- Consumers written against contract version 1 must account for the changed meaning of `power_limit_settable`.

## Platform and vendor support

| Component | Build requirement | Runtime source |
|-----------|-------------------|----------------|
| NVIDIA | None | Driver + `libnvidia-ml.so.1` (NVML) |
| AMD | None | `amdgpu` kernel driver, no ROCm |
| Intel | None | Level Zero + `libze_loader.so.1` |
| Apple Silicon | None | macOS ARM64 system frameworks, no `sudo` |
| Google Cloud TPU | None | PCI sysfs; a workload's `libtpu.so` for live metrics |
| AWS Neuron (Trainium, Inferentia) | None | `neuron` kernel driver sysfs, no Neuron runtime |
| System | None | OS CPU, memory, disk and network interfaces |

Missing vendor libraries or drivers are logged and skipped — never fatal.

### NVIDIA

Telemetry, device identity and process information come from NVML loaded at
runtime. Install the NVIDIA driver and `libnvidia-ml.so.1`; no CUDA toolkit is
needed. Power limits, application clocks and performance levels are available
through `plows-ctl nvidia` (root required).

On NixOS, the driver's userspace libraries live under
`/run/opengl-driver/lib`, which plow-smi searches automatically.

### AMD (`amdgpu`)

AMD GPUs are read from the open `amdgpu` kernel driver with no ROCm or
`libamd_smi`:

| Data | Source |
|------|--------|
| Devices | PCI display devices bound to `/sys/bus/pci/drivers/amdgpu`, in PCI order |
| Utilization, memory controller busy | `gpu_busy_percent`, `mem_busy_percent` |
| VRAM used / total | `mem_info_vram_used`, `mem_info_vram_total` |
| Temperature, power, power cap, fan RPM, clocks | `hwmon` (`temp*`, `power1_input`/`power1_average`, `power1_cap*`, `fan1_input`, `freq*`), falling back to `pp_dpm_sclk`/`pp_dpm_mclk` |
| UUID | `unique_id`, formatted as AMD SMI does |
| Name | `product_name`, else the `pci.ids` device name |
| Architecture | KFD topology `gfx_target_version` (for example `gfx1201`) |
| Processes | KFD `/sys/class/kfd/kfd/proc/<pid>/vram_<gpu>` (all users' compute jobs) and DRM `/proc/<pid>/fdinfo` (visible graphics clients) |
| Control | `power1_cap` (µW) and `power_dpm_force_performance_level`; root required |

Telemetry needs no privileges. In a container, mount the host root read-only
(for example at `/host`) and set `PLOWS_HOST_ROOT=/host`; `/sys` and `/proc`
are then read from there.

Partitioned GPUs are represented once per PCI device, with process VRAM summed
across all KFD partitions of that device. DRM process discovery also includes
video/JPEG/DMA activity, even when buffers reside in GTT instead of VRAM.

### Intel

Intel GPU telemetry comes from Intel Level Zero, loaded at runtime from
`libze_loader.so.1`. Use `plows-ctl intel list` and `plows-ctl intel info <GPU>`
for read-only inspection. Install the Level Zero loader and a compatible Intel
GPU driver for metrics to appear.

### Apple Silicon

Native ARM64 macOS builds (`aarch64-apple-darwin`) report the SoC as one
integrated GPU (`apple-soc-0`). **No `sudo` is required.**

- **Reported:** CPU/GPU activity and clocks, CPU/GPU/ANE power, temperatures, unified memory, per-cluster CPU tiers and Neural Engine power.
- **Not reported:** ANE utilization, frequency and temperature (not exposed by the OS). Shared RAM is exported as `apple_unified_memory_*`, never as dedicated VRAM. Unsupported counters are `null` in JSON, `N/A` in the TUI and absent from Prometheus.
- **Read-only:** no power limits, clock limits or persistence controls. `plows-ctl apply` refuses power control on Apple hardware.
- **Intel Macs:** system monitoring is available, but there is no Apple GPU backend.

```bash
plow-smi top
plow-smi ctl apple-list
plow-smi ctl apple-info --format json
plows-ctl apple info
plow-smi export --apple --system --bind 127.0.0.1
```

One-shot Apple commands wait for the first complete energy/power sample
(typically about a second, with a 15-second timeout).

Prometheus metrics reuse the `gpu_*` names for GPU values and add
`apple_cpu_*`, `apple_npu_*`, `apple_cpu_cluster_*{cluster=...}`,
`apple_temperature_celsius{sensor=...}` and
`apple_unified_memory_{used,total}_bytes`. `apple_compute_power_watts` is
CPU+GPU+ANE, not whole-system power.

Hardware validated on M4 Pro / macOS 26.5.1; other M-series Macs are intended
to work but unverified. Private Apple APIs may change between macOS releases.
See [DESIGN_APPLE_SILICON.md](DESIGN_APPLE_SILICON.md) for compatibility details
and direct Rust library integration.

### Google Cloud TPU

TPU chips are discovered from PCI sysfs alone (vendor `0x1ae0`), so a host or
TPU VM with no workload, or without `libtpu` installed, still lists every chip
and its generation.

| Data | Source |
|------|--------|
| Chips | PCI functions with vendor `0x1ae0`, in PCI order; one entry per chip, any count per host |
| Generation | PCI device id (plus subsystem id for v2/v3): v2, v3, v4, v5e, v5p, v6e. Unknown accelerator devices appear as `Google TPU (device 0x…)` |
| HBM total | Runtime value when a workload reports it, otherwise the generation specification |
| Duty cycle (reported as utilization), HBM used | libtpu monitoring SDK (`duty_cycle_pct`, `hbm_capacity_usage`, `hbm_capacity_total`) |
| libtpu version (reported as driver version) | `libtpu-<version>.dist-info` beside the library, else its build stamp |
| Processes | `/proc/<pid>/fd` links to the chip's `/dev/vfio/<group>` or `/dev/vfio/devices/vfioN` (v5e+) or `/dev/accelN` (v2–v4) |

Live metrics exist only while a workload runs. `libtpu` publishes them from
inside the owning process; plow-smi never opens a TPU itself. It loads
`libtpu.so` only once a process already holds a chip, and prefers the exact
library that process mapped (resolved through `/proc/<pid>/root`, so virtualenv
and container workloads are matched to their runtime). Set `TPU_LIBRARY_PATH`
to override the choice; otherwise `/lib`, `/usr/lib`, `/usr/local/lib` and
system Python `dist-packages`/`site-packages` are searched. Temperature, power
and clocks are not published by libtpu and remain `N/A`.

Values are attributed to the chips each workload holds. If several workloads on
different chips make an answer ambiguous, those chips say so instead of
guessing; other chips remain idle. On v2–v4 (`accel` driver), another user's
workload is invisible without root — `TPU_LIBRARY_PATH` lets plow-smi read it
anyway.

Missing live values are explained in `plow-smi top` and `ctl list`: no workload
uses the chip, the workload process is not visible, no usable `libtpu.so` was
found, or the runtime metrics service did not answer. Loading never delays
`top` or the exporter — chips show “waiting for the first TPU sample” until
ready; `ctl list` waits up to 15 seconds. Signal handlers changed during libtpu
initialization are restored on exit, so terminal close and graceful exporter
shutdown still work. If telemetry stays unavailable for 30 seconds while a chip
is held, the SDK client is recreated from the current workload's library. The
exporter reports chip state as `gpu_telemetry_state{...,state="idle"} 1`.
`ctl capabilities` lists TPUs as read-only devices.

Libraries found in process memory maps or on disk are loaded only when the file
and every ancestor directory are owned by root, the user running plow-smi or
(under `sudo`) the invoking user, and are writable by no one else (a per-user
group or sticky directory like `/tmp` is fine). `TPU_LIBRARY_PATH` is trusted
as given.

> **Breaking change for TPU dashboards:** TPUs now use `vendor="google"`, UUID
> `TPU-<pci address>` and the host-wide device index shared with GPUs. The
> earlier HTTP-scraping collector used `vendor="tpu"` with
> `tpu-<name>-chip-N` and the chip id as `gpu_index`; TPUs no longer export
> power or temperature. Update queries filtering on `vendor="tpu"`.

Validation: TPU support was validated on a v6e-1 TPU VM with libtpu 0.0.17 and
0.0.54. TPU support is included in every default build (the `tpu` cargo feature
remains as an alias of `gpu`) and adds no link-time dependency.

### AWS Neuron (Trainium, Inferentia)

Neuron devices are read from the `neuron` kernel driver's sysfs
(`/sys/devices/virtual/neuron_device/neuronN/`) and `/proc`. Only the driver
has to be loaded: no `libnrt`, no Neuron SDK, and plow-smi never opens
`/dev/neuronN`, so it takes none of the device's process slots and cannot
disturb a running workload. It opens sysfs files read-only; several of them
are writable by root (a write clears a counter, `ctrl/reset` resets the
device) and are never written.

| Data | Source |
|------|--------|
| Devices | `neuronN` directories, by index; one entry per device, `neuron_coreM` per NeuronCore |
| Name, architecture, serial | `info/architecture/{device_name,arch_type}`, `info/serial_number` (UUID `NEURON-<serial>`) |
| Utilization | Rate of the cores' accumulated busy time, `neuron_coreM/stats/application/other_info/nc_time_in_use/total`, averaged over the device's cores (picoseconds: agrees with `neuron-monitor`). Needs driver 2.30 or later |
| Memory used | Sum of `neuron_coreM/stats/memory_usage/device_mem/total` |
| Memory total | Product specification (Trainium2 96 GiB; Trainium, Inferentia2 32 GiB): the driver does not publish capacity |
| Temperature | Hottest die in `stats/hardware/temperature` |
| Power | Average percentage of the board's maximum, from `stats/hardware/power/utilization`, as `gpu_power_percent` |
| Memory errors | `stats/hardware/{mem,sram}_ecc_*`, as the counter `gpu_ecc_errors_total{memory,type}` |
| Driver version | `/sys/module/neuron/version` |
| Processes | `/proc/<pid>/fd` links to `/dev/neuronN`; runtime version from the `libnrt.so.<version>` the process maps |

Devices are listed again on every refresh, so ones that appear while the
driver is still loading, or after it is upgraded, show up without a restart.
`top` calls them NPUs and shows power as a percentage.

Utilization needs two readings: `top` and the exporter show it from their
second refresh, and `ctl list` waits half a second for it. Drivers before
2.30 add a workload's busy time only when it exits, so utilization is not
reported for them. Temperature needs a driver that publishes it (2.32 does,
2.31 does not). Power is published as a percentage of the board's maximum, not
in watts, so `gpu_power_usage_watts` is absent; PCI addresses are not linked from the
driver's virtual devices; per-process device memory needs the driver's data
store and is reported as 0 (unknown). Other users' processes need root to
inspect. `ctl capabilities` lists Neuron devices as read-only; the exporter
labels them `vendor="aws"`.

Validation: on a trn2.48xlarge (16 Trainium2 devices, 8 NeuronCores each),
utilization and memory agree with `neuron-monitor` under load with driver
2.32.27.0 and runtime 2.36.47.0. Busy time was also measured with drivers 2.25
to 2.31: it is live from 2.30, and added only when a workload exits before
that.

### Library search paths

Vendor libraries are loaded at runtime with `dlopen`. Each is tried by soname
first (honouring `LD_LIBRARY_PATH` and the system loader), then by absolute
path:

| Vendor | Absolute paths tried |
|--------|----------------------|
| NVIDIA (`libnvidia-ml.so.1`) | `/run/opengl-driver/lib`, standard Linux multiarch/lib64 directories, `/usr/local/nvidia/lib64` |
| Intel (`libze_loader.so.1`) | `/run/opengl-driver/lib`, standard Linux multiarch/lib64 directories |

Apple Silicon does not use `dlopen` for vendor libraries; it reads IOReport,
IOKit and sysctl from macOS directly.

### Troubleshooting: GPU not detected

1. Run `nvidia-smi`, or for AMD check `ls /sys/bus/pci/drivers/amdgpu`. If the driver is missing or failing, install or enable it first; plow-smi cannot report a GPU the driver does not expose.
2. On hybrid laptops, ensure the NVIDIA GPU is not powered off or blacklisted (for example `nouveau` blacklisted without the proprietary driver configured).
3. Check the library is visible: `ls /run/opengl-driver/lib/libnvidia-ml.so.1` on NixOS, or `ldconfig -p | grep nvidia-ml` on other distributions.
4. For a non-standard location, set `LD_LIBRARY_PATH` to the directory containing the library.
5. Run with `RUST_LOG=debug` to see why a vendor library failed to load.

## Nix and NixOS

Every binary builds and runs individually through the flake:

```bash
nix build                # unified plow-smi CLI (default package)
nix build .#plows-top
nix build .#plows-exporter
nix build .#all          # every binary in one derivation
nix build .#all-proot    # same, for PRoot-based Nix without user namespaces
nix run .#plows-top
nix flake check          # build + test every package
```

### NixOS module

`nixosModules.default` (`services.plow-smi-exporter`) runs the exporter as a
hardened systemd service:

```nix
{
  imports = [ plow-smi.nixosModules.default ];

  services.plow-smi-exporter = {
    enable = true;
    bind = "127.0.0.1";
    port = 9835;
    nvidia = true;
    system = true;
    wireguard = true;
    probe = [ "10.100.0.1" ];
    openFirewall = false;
  };
}
```

Module highlights:

- Defaults: `system = true`, `network = true`; vendor, TPU, WireGuard and probe collectors are opt-in. `all = true` overrides individual collector flags.
- `wireguard = true` adds `wireguard-tools` to the service path and grants `CAP_NET_ADMIN`. Probes grant `CAP_NET_RAW` when needed.
- `package`, `user`, `group`, `interval`, `logLevel`, `probeIntervalMs`, `extraFlags` and `openFirewall` are configurable.
- The service runs as `plow-smi-exporter` with systemd hardening (`NoNewPrivileges`, `ProtectSystem`, `ProtectHome`, `PrivateTmp`).

### NVIDIA driver on NixOS

The NVIDIA driver must be enabled in your system configuration; otherwise
there is no `libnvidia-ml.so.1` to load and no GPU is reported (`nvidia-smi`
will not exist either):

```nix
services.xserver.videoDrivers = [ "nvidia" ]; # add "modesetting" first on hybrid laptops
hardware.graphics.enable = true;
hardware.nvidia = {
  modesetting.enable = true;
  open = true; # RTX 20-series and newer; set false for older GPUs
  package = config.boot.kernelPackages.nvidiaPackages.stable;
};
```

Run `sudo nixos-rebuild switch` and reboot.

## Releases

Prebuilt archives are published to [GitHub Releases](https://github.com/infervisor/plow-smi/releases),
and also to the registry at `https://pdist.infervisor.ai/v1/plow-smi/` when its
Cloudflare R2 credentials are configured, for Linux and macOS on **x86_64** and
**aarch64 (ARM64)**. Every archive contains the four CLI binaries: `plow-smi`,
`plows-top`, `plows-exporter` and `plows-ctl`.

| Platform | GPU telemetry |
|----------|---------------|
| Linux x86_64 / aarch64 | NVIDIA, AMD, Intel and TPU share one build; no vendor SDKs needed to build |
| macOS aarch64 | Apple Silicon telemetry plus system monitoring |
| macOS x86_64 | System monitoring; no Apple GPU telemetry |

GPU support still depends on drivers being available for your platform.

```bash
# Download the archive for your platform and SHA256SUMS from the same release.
sha256sum --ignore-missing --check SHA256SUMS   # macOS: shasum -a 256 -c SHA256SUMS
tar -xzf plow-smi-<version>-x86_64-linux.tar.gz
./plow-smi-<version>-x86_64-linux/bin/plow-smi --help
```

**Keep the extracted directory together.** Add its `bin` directory to `PATH`,
or symlink an entry point into `/usr/local/bin`; do not copy Linux launchers
alone. No Nix installation is required.

- Rust dependencies are statically linked. Linux binaries retain dynamic glibc because a fully static musl executable cannot `dlopen` GPU drivers. The archive bundles a matching loader and its runtime dependencies under `lib/`, with small `/bin/sh` launchers in `bin/`. This avoids requiring the host's glibc version or a Nix store.
- Vendor libraries are **not bundled**. Install the NVIDIA driver/NVML or Intel Level Zero on the host. AMD needs only the `amdgpu` kernel driver. Standard distribution and NixOS driver directories are searched; use `LD_LIBRARY_PATH` for custom installations. Vendor libraries must match the host architecture and remain compatible with the bundled glibc. Linux kernel compatibility follows the glibc baseline pinned in `flake.lock`; real GPU hardware is not exercised by CI.
- macOS binaries link only Apple system libraries/frameworks and are ad-hoc signed (not notarized). They require no bundled third-party dylibs; OS compatibility follows the SDK/deployment target of the pinned Nix toolchain. Apple private telemetry APIs carry the caveats described above.

<details>
<summary><strong>Release process for maintainers</strong></summary>

`nix build .#release` produces `result/*.tar.gz` archives and per-archive
SHA-256 checksums.

`.github/workflows/release.yml` builds and tests all four native platforms on
pull requests, pushes to `main`, and manual runs. Linux archives are tested in
Ubuntu, Debian and Alpine containers without `/nix/store`, including mock
NVIDIA/AMD driver loading. Archives use normalized timestamps and ownership.
Linux runtime source archives include glibc/GCC source, patches, licenses and
the pinned Nix/application build recipes, distributed beside the binary
archives; runtime license texts are also included in the Linux binaries'
archive. Release tooling unit tests run in Actions and in `nix flake check`.

A merge to `main` is a release; nobody edits a version or pushes a tag by hand:

1. `nix run .#release-version` picks one patch past the newest `vX.Y.Z` tag, or the workspace version when it is ahead of that tag. A rerun resumes a tag already reserved for the same source commit.
2. Every platform runs `nix run .#bump -- <version>` and builds and tests at that version. Publication happens only after all four pass.
3. `nix run .#release-tag -- <version>` commits the bump and tags `v<version>`. That commit is kept by the tag only, so `main`'s `Cargo.toml` lags the tags.
4. Archives and `SHA256SUMS` are published to GitHub Releases. When Cloudflare R2 credentials are configured, platform archives are also published to pdist under `v1/plow-smi/<version>/<triple>/` with `index.json` and `latest`, written by `nix run .#publish-pdist -- artifacts <version> <commit>`; without those secrets the registry step is skipped. GitHub publishing uses `nix run .#publish-github -- artifacts <version>`. Publishing tools and dependencies are pinned by the flake; regression tests live in `checks.<system>.release-ci`. Publishing requires all four platforms, verifies existing objects on retries, and never overwrites a version; conditional writes prevent concurrent publishers from regressing `latest`.

For a minor or major release, run `nix run .#bump -- X.Y.0` and merge it. The
registry credentials are the `pdist` environment secrets
(`CLOUDFLARE_ACCOUNT_ID`, `CLOUDFLARE_R2_BUCKET`,
`CLOUDFLARE_R2_ACCESS_KEY_ID`, `CLOUDFLARE_R2_SECRET_ACCESS_KEY`); repository
Actions must be allowed to create releases and push tags. Linux runtime source
archives are on GitHub Releases only. `PDIST_S3_ENDPOINT` optionally overrides
the R2 endpoint for local S3 testing. Release tools run from the repository
root and use no ambient Python packages, AWS CLI, jq, or GNU text utilities.

</details>

## Development

```bash
cargo build --workspace --release
cargo test --workspace --all-features
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo audit --deny warnings
```

Release builds use thin LTO, one codegen unit and stripped symbols.

Read-only hardware validation and exporter measurements:

```bash
python3 scripts/validate-hardware.py --bin-dir target/release --vendor apple
python3 scripts/validate-hardware.py --bin-dir target/release --vendor nvidia

# Linux only: dry-run and failure contracts with a fake NVML driver
PLOW_TEST_BIN_DIR=target/release python3 -m unittest discover -s scripts -p 'test_*.py'
```

The hardware validator does not change clocks, power limits or CPU policies.
AMD and Intel require separate validation on hosts with those devices; real GPU
hardware is not exercised by CI.

## Documentation and contributing

- [ARCHITECTURE.md](ARCHITECTURE.md) — workspace and collector design
- [DESIGN_APPLE_SILICON.md](DESIGN_APPLE_SILICON.md) — Apple Silicon telemetry design and compatibility
- [crates/plows-exporter/README.md](crates/plows-exporter/README.md) — exporter metrics, labels and queries
- [crates/plows-gpu/README.md](crates/plows-gpu/README.md) — library overview
- [dashboards/gpu-system-overview.json](dashboards/gpu-system-overview.json) — Grafana dashboard
- [CONTRIBUTING.md](CONTRIBUTING.md) — development workflow and PR expectations
- [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md) — Contributor Covenant

Contributions are welcome. Report security vulnerabilities privately — see
[SECURITY.md](SECURITY.md) or email **shaswot@infervisor.ai**. Do not open a
public issue for a vulnerability.

## License

Copyright 2025 Shaswot Paudel. Licensed under the
[Apache License, Version 2.0](LICENSE).
