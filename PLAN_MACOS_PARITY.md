# macOS feature parity plan

Status: implemented on branch `feat/macos-parity` (2026-12-21), decisions D1–D6
as recommended. Validated by unit tests, fake-pmset contract tests and clippy
for both macOS targets; live Mac hardware validation is still to do
(`scripts/validate-hardware.py`).

Implementation notes that differ from the draft below:
- Driver statistics are vendor-neutral, since the same IOAccelerator reader
  serves Intel Macs: `gpu_shared_memory_{in_use,allocated}_bytes` (D1: still
  never `gpu_memory_*` for shared RAM), `gpu_renderer_utilization_percent`,
  `gpu_tiler_utilization_percent`, `gpu_core_count`, `gpu_active_residency_percent`
  (D2), and `gpu_recovery_count` as a gauge of the driver's running total.
- Fans: `apple_fan_rpm{fan}` and `apple_fan_max_rpm{fan}`.
- Control contract version 3: optional `system` object and
  `settings.system.power_mode`; CLI `plows-ctl macos power-mode | set-power-mode`,
  `plow-smi ctl macos-power-mode | macos-set-power-mode`.
- Service: `dist/macos/com.infervisor.plow-smi-exporter.plist` (shipped under
  `launchd/` in darwin archives) and `darwinModules.default`.

Goal: every feature plow-smi has on Linux works on macOS, on Apple Silicon
(arm64) and on Intel Macs (x86_64). Where macOS has no such control, the
nearest real macOS control takes its place, and the output says plainly what
is not available and why.

## 1. Where macOS stands today

| Area | Feature | Linux | macOS arm64 | macOS x86_64 | Gap / plan |
|---|---|---|---|---|---|
| GPU telemetry | utilization | yes | IOReport residency | **none** | P1 driver stats, P3 Intel Mac backend |
| | memory used / total | yes | **None** | **none** | P1 (`apple_gpu_memory_*`), P3 (dedicated memory) |
| | temperature | yes | SMC/HID | **none** | P3 (SMC + driver stats) |
| | power | yes | IOReport | **none** | P3 where the driver reports it |
| | fan | yes | **None** | **none** | P1/P3: SMC `F{n}Ac / F{n}Mx` |
| | clocks | yes | GPU clock only | **none** | memory clock not exposed: stays N/A |
| | driver version | yes | **None** | **none** | P1: macOS version + GPU driver bundle version |
| | GPU processes | NVIDIA/AMD/Intel/TPU | **empty** | **empty** | P2 |
| SoC | CPU/ANE power, clusters, sensors, unified memory | n/a | yes | n/a | keep |
| System | CPU, memory, disks, sensors, network (sysinfo) | yes | yes | yes | P5: check sensors on each arch |
| | cheap process count | `/proc` scan | full sysinfo scan | full sysinfo scan | P5: `proc_listallpids` |
| Network | interfaces | sysfs | NET_RT_IFLIST2 | NET_RT_IFLIST2 | keep |
| | WireGuard | `wg` | `wg` (Homebrew, root) | same | P5: docs + test; App Store app is not visible to `wg` |
| | ICMP probes | ping/raw socket | DGRAM, header handled | same | P5: live test in CI |
| Control | GPU power limit / clocks / perf / reset | NVIDIA, AMD | **none** | **none** | no macOS API exists: replaced by power mode (P4) |
| | CPU governor / max freq / EPP / RAPL | cpufreq | **none** | **none** | no macOS API exists: replaced by power mode (P4) |
| | `capabilities` / profiles / `apply` | full | read-only, rejects | CPU "no cpufreq" | P4: power mode as the profile lever |
| Apps | top | yes | yes, no GPU process rows | system only | P2/P3 |
| | exporter | yes | yes | system/network only | P1-P3 |
| Ops | service module | NixOS module | **none** | **none** | P6: nix-darwin module + launchd plist |
| | release archives | yes | ad-hoc signed | ad-hoc signed | P6: notarization decision |
| | CI | 2 Linux jobs | build + test + clippy | build + test + clippy | P0 green main; P7 contract tests |
| | hardware validation script | NVIDIA | Apple (M4 Pro only) | none | P7 |

Release state: `main` CI has failed since #12 (Linux audit and aarch64 clippy),
so nothing has been published since v0.1.2 (2026-11-13). Both macOS jobs pass.
PR #15 (`fix/cargo-audit`) is green on all four platforms.

## 2. Principles (same as the rest of the workspace)

- Read the GPU driver directly: the IOKit registry entries the driver itself
  publishes (`IOAccelerator` and its user clients). No root, no subprocess,
  no `powermetrics`, nothing new linked: IOKit is already loaded at runtime.
- Native handles live on the existing sampler thread; `refresh()` and getters
  only read the cached snapshot.
- Unknown is `None`/null/N/A/absent series, never a guess.
- Shared unified RAM is never reported as dedicated GPU memory.
- Every native parser takes plain data (CF dictionary converted to a Rust
  struct) so it is unit tested on Linux CI with fixtures captured from real
  Macs.

## 3. Phases (one PR each, own branch from main)

### P0. Green main, ship current features to macOS
Merge #15. The next main run publishes a release with TPU, network, GB10 and
everything since v0.1.2 for both macOS architectures.

### P1. GPU driver statistics (shared IOAccelerator reader)
New `crates/plows-gpu/src/ffi/ioaccel.rs`, compiled for all macOS targets:
- Walk `IOAccelerator` services; read `PerformanceStatistics`, `IOClass`,
  the parent PCI device `model`/`vendor-id` (Intel Macs) and `gpu-core-count`
  (Apple).
- Apple Silicon keys: `Device Utilization %`, `Renderer Utilization %`,
  `Tiler Utilization %`, `In use system memory`, `Alloc system memory`,
  `recoveryCount` (GPU resets).
- Pure `parse_stats(map) -> DriverStats` with per-vendor key tables; unknown
  keys are ignored.

Apple backend changes:
- `gpu_utilization` = driver `Device Utilization %` (matches Activity Monitor);
  IOReport residency kept as `apple_gpu_active_residency_percent`. *(decision D2)*
- New `apple_gpu_memory_in_use_bytes`, `apple_gpu_memory_allocated_bytes`,
  `apple_gpu_core_count`, `apple_gpu_renderer_utilization_percent`,
  `apple_gpu_tiler_utilization_percent`, `gpu_recovery_total` (counter).
  `gpu_memory_*` stays absent on Apple. *(decision D1)*
- `fan_speed`: SMC `FNum`, `F{n}Ac`, `F{n}Mn`, `F{n}Mx`: percent of range
  (trait unit), plus `apple_fan_rpm{fan=...}`. Fanless Macs: absent.
- `driver_version`: `kern.osproductversion` (+ build), shown like other vendors.
- top: GPU memory bar labelled "GPU in use (shared)"; ctl apple-info prints the
  new fields.

### P2. GPU processes on macOS
Each app that uses the GPU opens a user client under the accelerator; its
registry entry records `IOUserClientCreator` ("pid N, name") and per-queue
`AppUsage` with accumulated GPU time.
- Sampler reads them once per second, diffs GPU time per pid, gives each
  process's GPU share (%) over the interval.
- `GpuProcessInfo`: pid, device 0, `process_type` "graphics"/"compute" when
  known, `used_memory` 0 (macOS does not attribute GPU memory per process; shown
  N/A, not 0) *(needs a small `Option` or flag in `GpuProcessInfo`, decision D4)*,
  new optional `gpu_util_percent`.
- Works on Intel Macs through the same reader (P3).
- top Processes tab and exporter process metrics then fill in with no changes
  to the consumer loop. Exited processes disappear on the next sample.

### P3. Intel Mac GPU backend
`MacGpuBackend` (x86_64 macOS) built on the P1 reader, one device per
`IOAccelerator` (iGPU, dGPU, eGPU), reporting the real vendor (Intel/AMD) so
`--amd` / `--intel` filters work as on Linux.
- AMD keys: `GPU Activity(%)`, `vramUsedBytes`, `vramFreeBytes`,
  `Temperature(C)`, `Fan Speed(%)`, `Total Power(W)`, core/memory clocks when
  present. Dedicated VRAM goes into `gpu_memory_*` (it really is dedicated).
- Intel iGPU: `Device Utilization %`, in-use system memory (shared, Apple-style
  metric names).
- Name from the PCI `model`, PCI bus id from the registry location.
- SMC temperatures/fans also enabled on x86_64 (same SMC code, gated wider).
- Vendor gating: `AmdBackend`/`IntelBackend` stay Linux (sysfs/Level Zero);
  on macOS the loader routes those vendors to `MacGpuBackend`.

### P4. Control on macOS: power mode
macOS has no API for GPU power limits, clocks, perf levels or CPU governors.
Its real performance/power lever is the system power mode
(`pmset powermode`: 0 automatic, 1 low power, 2 high power where supported;
`lowpowermode` on older macOS). Needs root, like control on Linux.
- New `crates/plows-ctl/src/macos.rs`: read current/supported modes per power
  source (AC/battery); write with read-back.
- Write path: `/usr/bin/pmset` run once from `apply` (never in telemetry) with a
  timeout, argument vector only. *(decision D3: pmset vs. private IOPM call)*
- `capabilities`: new `system_power_mode` block (`current`, `supported`,
  `settable`, `error`); `contract_version` 3, Linux output unchanged except the
  version.
- Profiles on macOS: performance -> high power if supported else automatic;
  balanced -> automatic; power-saving -> low power. GPU and CPU entries are
  listed as unsupported with the reason "macOS exposes no per-device control".
- `apply` JSON accepts `{"settings":{"system":{"power_mode":"low"}}}`;
  `--dry-run` never writes.
- CLI: `plows-ctl macos power-mode [get|set auto|low|high]`,
  `plow-smi ctl macos-power-mode ...`; `cpu info` on macOS prints cluster
  frequencies/power from the Apple backend and the power mode instead of
  "no cpufreq".
- Intel Macs: same lever (low power mode on laptops, macOS 12+).

### P5. System and network parity
- Cheap process count on macOS: `proc_listallpids` (libSystem), same role as the
  Linux `/proc` path; fallback to sysinfo.
- Check sysinfo sensors/disks on both archs; avoid double-reporting temperatures
  already exported as `apple_temperature_celsius`.
- WireGuard: `wg` lookup already includes `/opt/homebrew/bin`; document that `wg show` needs
  root on macOS and that the App Store WireGuard app (Network Extension) is not
  visible; error message says so.
- Probes: run a loopback probe test on both macOS CI runners.

### P6. Running as a service, distribution
- nix-darwin module (`nix/darwin-module.nix`, `darwinModules.default`) with the
  same options as the NixOS module, as a launchd daemon.
- A launchd plist in the release archive + README section for non-Nix installs.
- Gatekeeper: archives are ad-hoc signed; browser downloads are quarantined.
  Notarization needs an Apple Developer ID. *(decision D5)*

### P7. Tests, validation, docs
- Fixtures: `PerformanceStatistics` and user-client dumps captured from M-series
  and (if available) Intel/AMD Macs, used by Linux and macOS unit tests.
- macOS contract test (like `test_driver_contracts.py`): fake `pmset` on a test
  path; capabilities and `apply --dry-run` never write; apply reads back.
- `validate-hardware.py`: `--vendor apple` checks processes under a Metal load,
  fan, power-mode read; new `--vendor mac-intel`.
- README: per-OS feature matrix (section 1, updated); DESIGN_APPLE_SILICON.md and
  ARCHITECTURE.md updated.

## 4. Decisions needed

- D1. Apple GPU memory as `apple_gpu_memory_*`, not `gpu_memory_*`? (recommended: yes)
- D2. Main `gpu_utilization` from the driver (Activity Monitor) rather than IOReport? (recommended: yes)
- D3. Power mode writes via `/usr/bin/pmset` (stable, documented) or the private
  IOPM preference call (no subprocess, may break)? (recommended: pmset)
- D4. Make per-process GPU memory `Option<u64>` (small API change in plows-gpu
  0.1.x)? (recommended: yes)
- D5. Notarize macOS releases (needs Developer ID + CI secrets) or stay ad-hoc?
- D6. Hardware for validation: M4 Pro available; any other M-series, or an Intel
  Mac with an AMD GPU?

## 5. What will still not exist on macOS (no OS interface)

Per-GPU power limits, clock locks, perf levels, GPU reset, persistence mode,
CPU governor / max frequency / EPP, RAPL zones, memory clock, per-process GPU
memory. Each is reported as unsupported with that reason; power mode is the
macOS control.

## 6. Order and size

P0 (merge) -> P1 (~600 lines) -> P2 (~400) -> P4 (~500) -> P3 (~500)
-> P5 (~200) -> P6 (~200) -> P7 alongside each PR (fixtures and tests ship with
the feature; validation script and matrix updated per PR).
