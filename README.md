# Plow SMI

[![License](https://img.shields.io/badge/License-Apache%202.0-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-2021-orange.svg?logo=rust&logoColor=white)](https://www.rust-lang.org/)
[![Nix](https://img.shields.io/badge/Nix-flakes-5277C3.svg?logo=nixos&logoColor=white)](https://nixos.org/)
[![Infervisor](https://img.shields.io/badge/by-Infervisor-111111.svg)](https://infervisor.ai)

Production-grade GPU observability and control for heterogeneous compute — NVIDIA, AMD, Intel, Apple Silicon and Google Cloud TPU — from one Rust workspace.

**No compile-time GPU SDKs.** Vendor libraries (`libnvidia-ml`, `libze_loader`, `libtpu`) are loaded at runtime with `dlopen`. AMD needs no library at all: telemetry and control come straight from the `amdgpu` kernel driver (sysfs, hwmon, KFD, DRM fdinfo), so ROCm is not required. One binary works on CPU-only hosts and enables GPUs automatically when drivers are present. On Apple Silicon, telemetry comes from macOS system frameworks, so nothing extra is installed.

![plows-top demo](assets/plows-top-demo.gif)

## Crates

| Crate | Role |
|-------|------|
| **plows-gpu** | Shared GPU layer: discover backends, metrics, processes, power/clock control |
| **plows-exporter** | Prometheus `/metrics` HTTP server |
| **plows-top** | Interactive TUI (htop for GPUs) |
| **plows-ctl** | List / info / set power & clocks (Apple Silicon: read-only telemetry) |
| **plows-cli** | Unified `plow-smi` binary (`export`, `top`, `ctl`) |

See [ARCHITECTURE.md](ARCHITECTURE.md) for the design.

## Quick start

```bash
git clone https://github.com/infervisor/plow-smi.git
cd plow-smi
cargo build --release
```

```bash
# Prometheus exporter
./target/release/plows-exporter --all
# → http://0.0.0.0:9835/metrics

# Terminal monitor
./target/release/plows-top

# Control
./target/release/plows-ctl nvidia list
./target/release/plows-ctl amd list
./target/release/plows-ctl apple info   # Apple Silicon, read-only

# Unified CLI (plow-smi alone opens the terminal monitor)
./target/release/plow-smi
./target/release/plow-smi export --all
./target/release/plow-smi ctl nvidia-list
./target/release/plow-smi ctl apple-info --format json   # Apple Silicon
./target/release/plow-smi export --apple --system         # Apple Silicon exporter
```

Dev:

```bash
cargo run -p plows-gpu --example discover
cargo run -p plows-exporter -- --nvidia --system
cargo test -p plows-gpu
```

Or via [Nix](https://nixos.org/) flakes — every binary builds and runs individually:

```bash
nix build                # unified plow-smi CLI (default package)
nix build .#plows-exporter
nix build .#all          # every binary in one derivation
nix run .#plows-top
nix flake check          # build + test every package
```

A NixOS module for running the exporter as a systemd service is available at
`nixosModules.default` (`services.plow-smi-exporter`).

## Binary releases

[GitHub Releases](https://github.com/infervisor/plow-smi/releases) and the
registry at `https://pdist.infervisor.ai/v1/plow-smi/` provide archives
for Linux and macOS, each on **x86_64** and **aarch64 (ARM64)**. Every archive
contains all four CLI binaries. Linux AMD, NVIDIA and Intel support share the
same build; no vendor SDK or GPU is needed to build it. macOS ARM64 supports
Apple Silicon; macOS x86_64 reads AMD and Intel GPUs from the macOS GPU driver.
GPU support still depends on drivers being available for your platform.

```bash
# Download the archive for your platform and SHA256SUMS from the same release.
sha256sum --ignore-missing --check SHA256SUMS  # macOS: shasum -a 256 -c SHA256SUMS
tar -xzf plow-smi-0.1.0-x86_64-linux.tar.gz
./plow-smi-0.1.0-x86_64-linux/bin/plow-smi --help
```

**Keep the extracted directory together.** Add its `bin` directory to `PATH`, or
symlink an entry point into `/usr/local/bin`; do not copy Linux launchers alone.
No Nix installation is required to run the releases.

Rust dependencies are statically linked. Linux retains dynamic glibc because a
fully static musl executable cannot `dlopen` GPU drivers. The archive bundles a
matching loader and its runtime dependencies under `lib/`, with small `/bin/sh`
launchers in `bin/`. This avoids requiring the host's glibc version or Nix store.
Vendor libraries are **not bundled**: install NVIDIA NVML or Intel Level Zero on
the host. AMD needs only the `amdgpu` kernel driver. Standard distribution and
NixOS driver directories are searched; use `LD_LIBRARY_PATH` for custom installations.
Vendor libraries and their dependencies must match the host architecture and
remain compatible with the bundled glibc. Linux kernel compatibility follows
the glibc baseline pinned in `flake.lock`; real GPU hardware is not exercised by CI.

macOS binaries link only Apple system libraries/frameworks and are ad-hoc signed
(not notarized; no Developer ID). They require no bundled third-party dylibs; OS compatibility
follows the SDK/deployment target of the pinned Nix toolchain. Apple private
telemetry APIs retain the compatibility caveats documented below.

Gatekeeper quarantines archives downloaded with a browser. The binaries are
not notarized, so clear the quarantine attribute once after verifying the checksum:

```bash
xattr -dr com.apple.quarantine plow-smi-*-darwin   # archives fetched by curl are not quarantined
```

Run the exporter as a launchd daemon with the plist shipped in `launchd/`:

```bash
sudo cp plow-smi-*-darwin/bin/plows-exporter /usr/local/bin/
sudo cp plow-smi-*-darwin/launchd/com.infervisor.plow-smi-exporter.plist /Library/LaunchDaemons/
sudo launchctl bootstrap system /Library/LaunchDaemons/com.infervisor.plow-smi-exporter.plist
curl -s http://127.0.0.1:9835/metrics | head
```

It listens on 127.0.0.1:9835 with every collector on; edit `ProgramArguments`
to change that. Logs go to `/var/log/plow-smi-exporter.log`.

### Building and publishing

```bash
nix build .#release       # result/*.tar.gz and per-archive SHA-256 checksums
```

`.github/workflows/release.yml` builds and tests all four native platforms on
pull requests, pushes to `main`, and manual runs. Linux archives are also
tested in Ubuntu, Debian and Alpine containers without `/nix/store`, including
mock NVIDIA/AMD driver loading. Archives use normalized timestamps and ownership.
Linux runtime source archives include glibc/GCC source, patches, licenses and
the pinned Nix and application build recipes; these are distributed beside the
binary archives. Runtime license texts are also included in the Linux binaries'
archive. Release tooling unit tests run both in Actions and `nix flake check`.

A merge to `main` is a release; nobody edits a version or pushes a tag by hand:

1. `nix run .#release-version` picks the version: one patch past the newest
   `vX.Y.Z` tag, or the workspace version when it is ahead of that tag. A rerun
   resumes a tag already reserved for the same source commit.
2. Every platform runs `nix run .#bump -- <version>` and builds and tests at
   that version. Only after all four pass does the workflow publish.
3. `nix run .#release-tag -- <version>` commits the bump and tags `v<version>`.
   That commit is kept by the tag only, so `main`'s `Cargo.toml` lags the tags.
4. Archives and `SHA256SUMS` go to GitHub Releases, and the platform archives
   go to pdist under `v1/plow-smi/<version>/<triple>/` with `index.json` and
   `latest`, written by `nix run .#publish-pdist -- artifacts <version> <commit>`.
   GitHub publishing uses `nix run .#publish-github -- artifacts <version>`.
   All tools and their dependencies are pinned by the flake; regression tests
   run in `checks.<system>.release-ci`. Publishing requires all four platforms,
   verifies existing objects on retries, and never overwrites a version.
   Conditional writes prevent concurrent publishers from regressing `latest`.

For a minor or major release, run `nix run .#bump -- X.Y.0` and merge it. The
registry credentials are the `pdist` environment's secrets
(`CLOUDFLARE_ACCOUNT_ID`, `CLOUDFLARE_R2_BUCKET`, `CLOUDFLARE_R2_ACCESS_KEY_ID`,
`CLOUDFLARE_R2_SECRET_ACCESS_KEY`); repository Actions must be allowed to
create releases and push tags. Linux runtime source archives are on GitHub
Releases only.

`PDIST_S3_ENDPOINT` optionally overrides the R2 endpoint for local S3 testing.
Release tools run from the repository root and use no ambient Python packages,
AWS CLI, jq, or GNU text utilities.

## Requirements

| Need | At build | At runtime |
|------|----------|------------|
| CUDA / ROCm / oneAPI SDKs | **Not required** | Not required |
| NVIDIA driver + `libnvidia-ml.so.1` | — | Optional (auto) |
| AMD `amdgpu` kernel driver (no ROCm) | — | Optional (auto) |
| Intel Level Zero + `libze_loader.so` | — | Optional (auto) |
| Apple Silicon (macOS, ARM64) | — | Built in (macOS system frameworks) |
| AMD / Intel GPUs on Intel Macs (macOS, x86_64) | — | Built in (macOS GPU driver via IOKit) |
| Google Cloud TPU: chips from PCI sysfs; live metrics from a workload's `libtpu.so` | — | Optional (auto) |

Missing vendors are logged and skipped — never crash the process.

### Apple Silicon

Native ARM64 macOS support (`aarch64-apple-darwin`) reports the SoC as one
integrated GPU (`apple-soc-0`). **No sudo required.**

- **Reported:** GPU utilization from the macOS GPU driver (with renderer, tiler
  and IOReport active residency alongside), GPU memory the driver has in use,
  GPU core count, GPU recoveries, per-process GPU time (`top` Processes tab),
  clocks, power (CPU/GPU/ANE), temperatures, fans, unified memory,
  per-cluster CPU tiers, and Neural Engine power.
- **Not reported:** ANE utilization, frequency and temperature (unavailable from
  the OS). Shared RAM is exposed as `apple_unified_memory_*`, never as dedicated
  VRAM. Unsupported counters are `null` in JSON, `N/A` in the TUI and absent from
  Prometheus.
- **Control:** macOS has no GPU power or clock limits, so GPUs are read-only and
  `plows-ctl apply` refuses GPU settings. The control macOS does have is the
  system power mode (automatic / low / high), set through `pmset` (needs root).
  Profiles map to it: `power-saving` → low, `balanced` → automatic,
  `performance` → high where the Mac offers it, else automatic.
- **Intel Macs** report their AMD and Intel GPUs from the macOS GPU driver:
  utilization, dedicated VRAM (AMD), temperature, fan, power and clocks where the
  driver publishes them, plus per-process GPU time. Read-only, like Apple Silicon.

### macOS feature matrix

| Feature | Linux | macOS Apple Silicon | macOS Intel |
|---|---|---|---|
| GPU utilization, memory, temperature, power, clocks | ✓ | ✓ (shared memory under `gpu_shared_memory_*`) | ✓ where the driver reports it |
| Per-process GPU usage | ✓ | ✓ (GPU time share; no per-process memory) | ✓ (GPU time share) |
| Fans | ✓ (GPU) | ✓ (SMC, RPM) | ✓ (driver %, SMC RPM) |
| CPU / RAM / disk / network / WireGuard / probes | ✓ | ✓ (`wg` needs root) | ✓ |
| GPU power limits / clocks | NVIDIA, AMD | — | — |
| CPU control | cpufreq | system power mode | system power mode |
| Service | systemd, NixOS module | launchd plist, nix-darwin module | launchd plist, nix-darwin module |

```bash
plows-ctl macos power-mode                         # current mode and what this Mac offers
sudo plows-ctl macos set-power-mode low            # or: plow-smi ctl macos-set-power-mode low
printf '%s\n' '{"profile":"power-saving"}' | sudo plows-ctl apply
```

```bash
plow-smi top                                       # TUI: CPU/GPU/ANE + shared RAM
plow-smi ctl apple-list                            # list devices
plow-smi ctl apple-info --format json              # one-shot telemetry
plow-smi export --apple --system --bind 127.0.0.1  # Prometheus on :9835
plows-ctl apple info                               # same via plows-ctl
```

One-shot commands wait about 1.1 seconds to collect a complete energy sample.

Prometheus metrics reuse the `gpu_*` names for GPU values and add `apple_cpu_*`,
`apple_npu_*`, `apple_cpu_cluster_*{cluster=...}`,
`apple_temperature_celsius{sensor=...}`, `apple_fan_rpm{fan=...}`, `apple_fan_max_rpm{fan=...}`
and `apple_unified_memory_{used,total}_bytes`. Driver statistics on every Mac GPU:
`gpu_renderer_utilization_percent`, `gpu_tiler_utilization_percent`,
`gpu_shared_memory_{in_use,allocated}_bytes`, `gpu_recovery_count`, `gpu_core_count`
and `gpu_active_residency_percent` (IOReport, Apple Silicon).
`apple_compute_power_watts` is CPU+GPU+ANE, not whole-system power.

Hardware validated on M4 Pro / macOS 26.5.1; other M-series Macs are intended but
unverified. Apple private APIs may change between macOS releases. See
[DESIGN_APPLE_SILICON.md](DESIGN_APPLE_SILICON.md) for compatibility and direct
Rust library integration details.

### Library search paths

Vendor libraries are loaded at runtime with `dlopen`. Each is tried by soname
first (honouring `LD_LIBRARY_PATH` and the system loader), then by absolute path:

| Vendor | Absolute paths tried |
|--------|----------------------|
| NVIDIA (`libnvidia-ml.so.1`) | `/run/opengl-driver/lib`, standard Linux multiarch/lib64 directories, `/usr/local/nvidia/lib64` |
| Intel (`libze_loader.so.1`) | `/run/opengl-driver/lib`, standard Linux multiarch/lib64 directories |

Apple Silicon does not use `dlopen` for vendor libraries; it reads IOReport, IOKit
and sysctl from macOS directly.

### AMD (amdgpu driver)

AMD GPUs are read from the open `amdgpu` kernel driver, with no ROCm or
`libamd_smi`:

| Data | Source |
|------|--------|
| Devices | PCI display devices bound to `/sys/bus/pci/drivers/amdgpu`, in PCI order |
| Utilization, memory controller busy | `gpu_busy_percent`, `mem_busy_percent` |
| VRAM used / total | `mem_info_vram_used`, `mem_info_vram_total` |
| Temperature (junction → edge → mem), power, power cap, fan RPM, clocks | `hwmon` (`temp*`, `power1_input`/`power1_average`, `power1_cap*`, `fan1_input`, `freq*`), falling back to `pp_dpm_sclk`/`pp_dpm_mclk` |
| UUID | `unique_id`, formatted exactly as AMD SMI does |
| Name | `product_name`, else the `pci.ids` device name |
| Architecture | KFD topology `gfx_target_version` (e.g. `gfx1201`) |
| Processes | KFD `/sys/class/kfd/kfd/proc/<pid>/vram_<gpu>` (all users' compute jobs) and DRM `/proc/<pid>/fdinfo` (graphics clients the caller may inspect) |
| Control | `power1_cap` (µW) and `power_dpm_force_performance_level`; root required |

Telemetry needs no privileges. In a container, mount the host root read-only
(for example at `/host`) and set `PLOWS_HOST_ROOT=/host`; `/sys` and `/proc` are
then read from there.

Partitioned GPUs are represented once per PCI device; process VRAM is summed
across all of that device's KFD partitions. DRM process discovery also includes
video/JPEG/DMA activity, even when buffers reside in GTT instead of VRAM.

### Google Cloud TPU

TPU chips are listed from PCI sysfs alone, so a TPU VM with no workload, or no
libtpu installed, still shows every chip and its generation:

| Data | Source |
|------|--------|
| Chips | PCI functions with vendor `0x1ae0`, in PCI order (one per chip, any count per host) |
| Generation | PCI device id (and subsystem id for v2/v3): v2, v3, v4, v5e, v5p, v6e. A newer accelerator-class device is listed as `Google TPU (device 0x…)` |
| HBM total | Runtime value when a workload reports it, else the generation's specification |
| Duty cycle (reported as utilization), HBM used | libtpu monitoring SDK (`duty_cycle_pct`, `hbm_capacity_usage`, `hbm_capacity_total`) |
| libtpu version (reported as driver version) | `libtpu-<version>.dist-info` beside the library, else its build stamp |
| Processes | `/proc/<pid>/fd` links to the chip's `/dev/vfio/<group>` or `/dev/vfio/devices/vfioN` (v5e and later) or `/dev/accelN` (v2–v4) |

Live metrics exist only while a workload runs: libtpu publishes them from
inside the process that owns the chips. plow-smi never opens a TPU itself. It
loads `libtpu.so` with `dlopen` only once some process already holds a chip, and
then prefers the exact library that process mapped (read through
`/proc/<pid>/root`, so a virtualenv or another container is found and the SDK
matches the runtime version). `TPU_LIBRARY_PATH` overrides the choice; otherwise
`/lib`, `/usr/lib`, `/usr/local/lib` and system Python `dist-packages`/`site-packages`
are tried. The binary itself links only glibc; libtpu is never a link-time
dependency. Temperature, power and clocks are not published for TPUs and stay
`N/A`.

Values are attributed to the chips the workload holds, as the PCI `enable`
counts and `/proc` show them: a workload given a subset (`TPU_VISIBLE_CHIPS`)
fills only its chips, whether its chips report one value each or one per
TensorCore (v2, v3, v4, v5p), and the other chips stay idle. When several
workloads hold different chips, whose runtime answered cannot be known, so
those chips say so instead of showing values. Values are never guessed onto a
chip. On v2–v4 (the `accel` driver) another user's workload is invisible
without root; setting `TPU_LIBRARY_PATH` lets plow-smi read it anyway.

Whenever live values are missing, `plow-smi top` and `ctl list` say why: no
workload is using the chip (read without privileges from the PCI `enable`
count that `vfio-pci` keeps), the workload's process is not visible to this
user, no usable `libtpu.so` was found, or the runtime metrics service did not
answer. Loading libtpu does not change how plow-smi handles signals: libtpu's
initialization ignores `SIGHUP` and installs its own handlers, and plow-smi
restores those it changed afterwards (handlers the exporter registered
meanwhile are kept), so closing the terminal still ends `top` and the exporter
still shuts down gracefully. Loading never delays `top` or the exporter: chips
show "waiting for the first TPU sample" until it is done; `ctl list` waits up
to 15 s for it. `ctl capabilities` lists TPUs as read-only devices.

Libraries found in a workload's memory maps or on disk are loaded only when
the file and every directory above it are owned by root, the user running
plow-smi or (under `sudo`) the invoking user, and writable by no one else
(a per-user group, or a sticky directory such as `/tmp`, is fine), so a
privileged monitor never runs code another user could have placed or swapped;
`TPU_LIBRARY_PATH` is trusted as given. If metrics stay unavailable for
30 s while a chip is held (a workload restarted with another libtpu), the SDK
client is recreated from the current workload's library. The exporter reports
each chip's state as `gpu_telemetry_state{...,state="idle"} 1`.

> **Breaking change for TPU dashboards.** The earlier HTTP-scraping TPU
> collector labelled series `vendor="tpu"` with uuid `tpu-<name>-chip-N` and
> the chip id as `gpu_index`. TPUs now use `vendor="google"`, uuid
> `TPU-<pci address>` and the host-wide device index shared with GPUs, and
> no longer export power or temperature (the runtime does not publish them).
> Update queries filtering on `vendor="tpu"`.

```bash
plow-smi                       # terminal monitor: TPU rows, duty cycle, HBM, status
plow-smi ctl list              # chips, generation, HBM, and why values are missing
plow-smi export --tpu          # Prometheus, vendor="google"
```

The monitor sizes every section from its content, so no rows are left blank:
the CPU panel is a summary line plus every core as htop bars, compact
`12 ▅▅▏  42` cells or a one-character heat map, whichever fits (`e` switches to
full per-core bars); the memory panel is fitted to its lines; each GPU or TPU
gets three lines (one when space is short); history charts take up to ten
rows; and whatever remains shows the top processes, accelerator users first.
On small terminals the charts go first, then the CPU grid scrolls, so every
device stays visible.

### NixOS

The NVIDIA driver must be enabled in your system configuration, otherwise there
is no `libnvidia-ml.so.1` to load and no GPU is reported (`nvidia-smi` will not
exist either):

```nix
services.xserver.videoDrivers = [ "nvidia" ];   # add "modesetting" first on hybrid laptops
hardware.graphics.enable = true;
hardware.nvidia = {
  modesetting.enable = true;
  open = true;   # RTX 20-series and newer; set false for older GPUs
  package = config.boot.kernelPackages.nvidiaPackages.stable;
};
```

Run `sudo nixos-rebuild switch` and reboot. NixOS exposes the driver's userspace
libraries under `/run/opengl-driver/lib`, which is outside the default loader
path; plow-smi searches it automatically, so `LD_LIBRARY_PATH` is not needed.

### nix-darwin

```nix
{
  inputs.plow-smi.url = "github:infervisor/plow-smi";
  outputs = { nix-darwin, plow-smi, ... }: {
    darwinConfigurations.my-mac = nix-darwin.lib.darwinSystem {
      modules = [
        plow-smi.darwinModules.default
        { services.plow-smi-exporter = { enable = true; wireguard = true; }; }
      ];
    };
  };
}
```

The module runs `plows-exporter` as the launchd daemon
`com.infervisor.plow-smi-exporter`, with the same collector options as the NixOS
module. It binds 127.0.0.1 by default; set `user` to run it unprivileged.

### Network and WireGuard

The exporter also reports interface counters (bytes, packets, errors, drops,
link state) on Linux and macOS, WireGuard peers (last handshake, transfer) and ICMP probes (loss,
round-trip time):

```bash
# Interface counters on Linux/macOS, including plower0, inferos* and utun*
plows-exporter --network
# Interfaces and WireGuard (wg needs CAP_NET_ADMIN, so run as root)
sudo plows-exporter --network --wireguard
# Also ping every WireGuard peer, and one extra address
sudo plows-exporter --all --probe-wireguard-peers --probe 10.100.0.1
```

`--all` includes interfaces and WireGuard but never probes, since probes send
traffic. The series, labels and example queries are in
[crates/plows-exporter/README.md](crates/plows-exporter/README.md).

### Troubleshooting: GPU not detected

1. Run `nvidia-smi`, or for AMD `ls /sys/bus/pci/drivers/amdgpu`. If it is missing or fails,
   install or enable the vendor driver first; plow-smi cannot report a GPU the driver does not expose.
2. On a hybrid laptop, make sure the NVIDIA GPU is not powered off or blacklisted
   (for example `nouveau` blacklisted with no proprietary driver configured).
3. Check the library is visible: `ls /run/opengl-driver/lib/libnvidia-ml.so.1`
   (NixOS) or `ldconfig -p | grep nvidia-ml` (other distributions).
4. For a non-standard location, set `LD_LIBRARY_PATH` to the directory containing
   the library.
5. Run with `RUST_LOG=debug` to see why a vendor library failed to load.

## Features

- Multi-vendor metrics: NVIDIA, AMD, Intel and Apple Silicon (util, memory, temp, power, clocks, fan), on Linux and macOS
- Google Cloud TPU: every chip and its generation from PCI; duty cycle and HBM via runtime-loaded libtpu
- Apple Silicon SoC telemetry: CPU/GPU/ANE power, per-cluster CPU tiers, sensors, unified memory (no sudo)
- Runtime backend discovery (multiple vendors active at once)
- Prometheus metrics with per-device labels
- Network interface counters, WireGuard peer health and ICMP loss/RTT probes
- TUI with GPU + system + process view
- Power limits / clocks / perf levels (NVIDIA + AMD on Linux; needs privileges). On macOS the system power mode is the control; GPUs are read-only
- Structured logging via `tracing`

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md). Please follow the
[Code of Conduct](CODE_OF_CONDUCT.md).

## Security

Report vulnerabilities privately — see [SECURITY.md](SECURITY.md).

## License

Copyright 2025 Shaswot Paudel.

Licensed under the [Apache License, Version 2.0](LICENSE).

## Code of Conduct

This project follows the [Contributor Covenant](CODE_OF_CONDUCT.md).
Report unacceptable behavior to **shaswot@infervisor.ai**.

## Collection cost and control contract

Both `plow-smi export` and `plows-exporter` use the same server and accept
`--interval SECONDS` (positive integer), IPv4/IPv6 `--bind`, and SIGINT/SIGTERM.
The server uses one async thread and at most four blocking workers. CPU, memory,
network and GPU counters refresh each collection; process counts, disks and
system temperature sensors refresh at most once per five seconds. Apple SoC
telemetry retains its independent one-second sampler. The TUI refreshes its
process table while the Processes tab is visible.

Release builds use thin LTO, one codegen unit, and stripped symbols. TPU
support is part of every build (the `tpu` cargo feature remains as an alias of
`gpu`) and adds no link-time dependency: libtpu is loaded at runtime.

`plow-smi ctl` now also exposes `capabilities`, `apply`, and `cpu`, matching
`plows-ctl`. Control JSON **contract version 2** makes capabilities and dry runs
read-only. **Contract version 3** adds the optional `system` object (macOS power
mode: mechanism, current mode, modes offered, settable) and `settings.system.power_mode`
in profiles and `apply`; consumers ignoring unknown fields need no change.
`power_limit_settable` means a setter and usable limit queries are
available; write permission is checked only during an actual apply. Consumers
requiring version 1 must explicitly handle this changed meaning. Missing list
telemetry is `null` in JSON and `N/A` in text. System collector construction is
fallible with sysinfo 0.40: library callers use `SystemCollector::new()?`.

```bash
plow-smi ctl capabilities --format json
printf '%s\n' '{"profile":"balanced"}' | plow-smi ctl apply --dry-run
cargo test --workspace --all-features
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo audit --deny warnings
# Read-only live telemetry, exporter measurements and TUI/terminal checks:
python3 scripts/validate-hardware.py --bin-dir target/release --vendor apple
python3 scripts/validate-hardware.py --bin-dir target/release --vendor nvidia
python3 scripts/validate-hardware.py --bin-dir target/release --vendor amd     # Intel Mac with AMD GPU
# Dry-run and failure contracts: fake NVML and amdgpu (Linux), fake pmset (any Unix).
PLOW_TEST_BIN_DIR=target/release python3 -m unittest discover -s scripts -p 'test_*.py'
```

The hardware validator does not change clocks, power limits or CPU policies.
AMD/Intel hardware requires separate validation on hosts with those devices. TPU support was validated on a v6e-1 TPU VM with libtpu 0.0.17 and 0.0.54.
