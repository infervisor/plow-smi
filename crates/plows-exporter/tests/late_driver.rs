//! The exporter can start before the `neuron` driver is loaded (boot order,
//! driver upgrade): devices must appear in its metrics once the driver does.
#![cfg(all(target_os = "linux", feature = "gpu"))]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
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

#[test]
fn neuron_devices_that_appear_after_startup_are_exported() {
    let root = tempfile_dir();
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let _exporter = Exporter(
        Command::new(env!("CARGO_BIN_EXE_plows-exporter"))
            .args(["--neuron", "--interval", "1", "--bind", "127.0.0.1"])
            .args(["--port", &port.to_string()])
            .env("PLOWS_HOST_ROOT", &root)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    wait_for("exporter", || scrape(port).is_some());
    assert!(!scrape(port).unwrap().contains("vendor=\"aws\""));

    let device = root.join("sys/devices/virtual/neuron_device/neuron0");
    for (file, text) in [
        ("info/architecture/device_name", "Trainium2"),
        ("info/serial_number", "late"),
        ("neuron_core0/stats/memory_usage/device_mem/total", "4096"),
        ("stats/hardware/mem_ecc_uncorrected", "2"),
        ("stats/hardware/power/utilization", "1,10.0,20.0,12.5"),
    ] {
        let path = device.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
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
    let _ = std::fs::remove_dir_all(&root);
}

fn tempfile_dir() -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("plows-late-driver-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}
