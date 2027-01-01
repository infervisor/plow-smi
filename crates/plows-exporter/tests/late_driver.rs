//! The exporter can start before the `neuron` driver is loaded (boot order,
//! driver upgrade): devices must appear in its metrics once the driver does.
#![cfg(all(target_os = "linux", feature = "gpu"))]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct Exporter(Child);

impl Drop for Exporter {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn scrape(port: u16) -> Option<String> {
    let mut s = TcpStream::connect(("127.0.0.1", port)).ok()?;
    s.write_all(b"GET /metrics HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .ok()?;
    let mut text = String::new();
    s.read_to_string(&mut text).ok()?;
    Some(text)
}

fn wait_for(what: &str, mut ready: impl FnMut() -> bool) {
    let start = Instant::now();
    while !ready() {
        assert!(start.elapsed() < Duration::from_secs(20), "no {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn start(collectors: &[&str], root: &Path) -> (Exporter, u16) {
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let exporter = Exporter(
        Command::new(env!("CARGO_BIN_EXE_plows-exporter"))
            .args(collectors)
            .args(["--interval", "1", "--bind", "127.0.0.1"])
            .args(["--port", &port.to_string()])
            .env("PLOWS_HOST_ROOT", root)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    wait_for("exporter", || scrape(port).is_some());
    (exporter, port)
}

fn write(root: &Path, files: &[(&str, &str)]) {
    for (file, text) in files {
        let path = root.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
}

const SYSFS: &str = "sys/devices/virtual/neuron_device";

#[test]
fn neuron_devices_that_appear_after_startup_are_exported() {
    let root = temp_root("alone");
    let (_exporter, port) = start(&["--neuron"], &root);
    assert!(!scrape(port).unwrap().contains("vendor=\"aws\""));

    let device = root.join(SYSFS).join("neuron0");
    write(
        &device,
        &[
            ("info/architecture/device_name", "Trainium2"),
            ("info/serial_number", "late"),
            ("neuron_core0/stats/memory_usage/device_mem/total", "4096"),
            ("stats/hardware/mem_ecc_uncorrected", "2"),
            ("stats/hardware/power/utilization", "1,10.0,20.0,12.5"),
        ],
    );
    let mut text = String::new();
    wait_for("device in the metrics", || {
        text = scrape(port).unwrap_or_default();
        [
            "gpu_memory_used_bytes{",
            "gpu_power_percent{",
            "gpu_ecc_errors_total{",
        ]
        .iter()
        .all(|m| text.contains(m))
    });
    let line = |m: &str| text.lines().find(|l| l.starts_with(m)).unwrap().to_string();
    assert!(line("gpu_memory_used_bytes{").ends_with(" 4096"));
    assert!(line("gpu_power_percent{").ends_with(" 12.5"));
    let ecc = line("gpu_ecc_errors_total{");
    assert!(ecc.contains("memory=\"device\"") && ecc.contains("type=\"uncorrected\""));
    assert!(ecc.ends_with(" 2"));

    // The driver is still adding devices: the next one is picked up too.
    write(
        &root.join(SYSFS).join("neuron1"),
        &[("info/serial_number", "later")],
    );
    wait_for("second device", || {
        scrape(port).is_some_and(|t| t.contains("uuid=\"NEURON-later\""))
    });

    // Unloaded: its devices leave the metrics.
    std::fs::remove_dir_all(root.join("sys")).unwrap();
    wait_for("devices to go", || {
        scrape(port).is_some_and(|t| !t.contains("vendor=\"aws\""))
    });
    let _ = std::fs::remove_dir_all(&root);
}

/// Another vendor's device at startup does not end the wait for Neuron, and
/// keeps its index when Neuron devices appear.
#[test]
fn neuron_devices_are_found_late_next_to_another_vendor() {
    let root = temp_root("mixed");
    std::fs::create_dir_all(root.join("sys/bus/pci/drivers/amdgpu/0000:03:00.0")).unwrap();
    let amd = "sys/bus/pci/devices/0000:03:00.0";
    write(
        &root.join(amd),
        &[
            ("class", "0x030000"),
            ("vendor", "0x1002"),
            ("device", "0x7551"),
            ("gpu_busy_percent", "42"),
            ("mem_info_vram_used", "1024"),
            ("mem_info_vram_total", "4096"),
        ],
    );
    let (_exporter, port) = start(&["--amd", "--neuron"], &root);
    let has = |labels: &str| {
        scrape(port).is_some_and(|t| {
            t.lines()
                .any(|l| l.starts_with("gpu_memory_used_bytes{") && l.contains(labels))
        })
    };
    // Labels are written in name order.
    let amd_series = || {
        scrape(port).is_some_and(|t| {
            t.lines().any(|l| {
                l.starts_with("gpu_memory_used_bytes{")
                    && l.contains("vendor=\"amd\"")
                    && l.contains("gpu_index=\"0\"")
            })
        })
    };
    wait_for("AMD device", amd_series);
    assert!(!has("vendor=\"aws\""));

    write(
        &root.join(SYSFS).join("neuron0"),
        &[("neuron_core0/stats/memory_usage/device_mem/total", "4096")],
    );
    wait_for("Neuron device", || has("vendor=\"aws\""));
    assert!(amd_series());
    let _ = std::fs::remove_dir_all(&root);
}

fn temp_root(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("plows-late-driver-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}
