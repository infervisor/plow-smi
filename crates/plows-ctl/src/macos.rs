//! macOS system power mode, the one performance/power control macOS offers.
//!
//! macOS has no interface for GPU power limits, clocks or performance levels,
//! nor for CPU governors, frequency caps or EPP. What it does offer is the
//! system power mode — Automatic, Low Power, and High Power on Macs that have
//! it — set with `pmset` (root required). `plows-ctl` uses it for profiles.
//!
//! Reads run `pmset -g` and `pmset -g cap`; writes run `pmset -a ...` once,
//! with an argument vector (no shell) and a timeout. Parsing is plain Rust and
//! tested on every host.

use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// The installed `pmset`. Tests point `PLOWS_PMSET` at a fake.
pub const PMSET: &str = "/usr/bin/pmset";
/// Environment variable naming another `pmset` (contract tests).
pub const PMSET_ENV: &str = "PLOWS_PMSET";
const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_OUTPUT: u64 = 256 * 1024;

/// A system power mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PowerMode {
    Automatic,
    Low,
    High,
}

impl PowerMode {
    pub const ALL: [PowerMode; 3] = [PowerMode::Automatic, PowerMode::Low, PowerMode::High];

    pub fn as_str(self) -> &'static str {
        match self {
            PowerMode::Automatic => "automatic",
            PowerMode::Low => "low",
            PowerMode::High => "high",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.as_str() == s)
    }
}

/// Which `pmset` setting carries the mode on this Mac.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mechanism {
    /// `powermode` 0/1/2 (newer macOS).
    PowerMode,
    /// `lowpowermode` 0/1, plus `highpowermode` 0/1 where supported.
    LowPowerMode { high: bool },
}

/// The power mode as `pmset` reports it for the active power source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PowerModeState {
    pub mechanism: Mechanism,
    pub current: Option<PowerMode>,
    pub supported: Vec<PowerMode>,
}

/// The value of `key` in `pmset -g` output (` key   value` lines).
fn setting(text: &str, key: &str) -> Option<u32> {
    text.lines().find_map(|line| {
        let mut words = line.split_whitespace();
        (words.next()? == key).then(|| words.next()?.parse().ok())?
    })
}

fn has_word(text: &str, key: &str) -> bool {
    text.lines()
        .any(|l| l.split_whitespace().next() == Some(key))
}

/// Parse `pmset -g` (settings) and `pmset -g cap` (capabilities). `None`
/// when this Mac has no power mode at all.
pub fn parse(settings: &str, capabilities: &str) -> Option<PowerModeState> {
    let high_cap = has_word(capabilities, "highpowermode") || has_word(settings, "highpowermode");
    if let Some(v) = setting(settings, "powermode") {
        let current = match v {
            0 => Some(PowerMode::Automatic),
            1 => Some(PowerMode::Low),
            2 => Some(PowerMode::High),
            _ => None,
        };
        let mut supported = vec![PowerMode::Automatic, PowerMode::Low];
        if high_cap || current == Some(PowerMode::High) {
            supported.push(PowerMode::High);
        }
        return Some(PowerModeState {
            mechanism: Mechanism::PowerMode,
            current,
            supported,
        });
    }
    let low = setting(settings, "lowpowermode");
    if low.is_none() && !has_word(capabilities, "lowpowermode") {
        return None;
    }
    let high = setting(settings, "highpowermode");
    let current = match (low, high) {
        (Some(1), _) => Some(PowerMode::Low),
        (_, Some(1)) => Some(PowerMode::High),
        (Some(0), _) => Some(PowerMode::Automatic),
        _ => None,
    };
    let mut supported = vec![PowerMode::Automatic, PowerMode::Low];
    if high_cap {
        supported.push(PowerMode::High);
    }
    Some(PowerModeState {
        mechanism: Mechanism::LowPowerMode { high: high_cap },
        current,
        supported,
    })
}

/// The `pmset` writes, in order, that select `mode` on every power source.
pub fn write_args(mechanism: Mechanism, mode: PowerMode) -> Vec<Vec<String>> {
    let set = |k: &str, v: u32| vec!["-a".to_string(), k.to_string(), v.to_string()];
    match mechanism {
        Mechanism::PowerMode => vec![set(
            "powermode",
            match mode {
                PowerMode::Automatic => 0,
                PowerMode::Low => 1,
                PowerMode::High => 2,
            },
        )],
        Mechanism::LowPowerMode { high } => {
            let mut out = vec![set("lowpowermode", u32::from(mode == PowerMode::Low))];
            if high {
                out.push(set("highpowermode", u32::from(mode == PowerMode::High)));
            }
            out
        }
    }
}

/// The `pmset` command.
#[derive(Debug, Clone)]
pub struct PmSet {
    binary: PathBuf,
}

impl Default for PmSet {
    fn default() -> Self {
        Self::system()
    }
}

impl PmSet {
    /// `/usr/bin/pmset`, or `$PLOWS_PMSET` when set.
    pub fn system() -> Self {
        let binary = std::env::var_os(PMSET_ENV)
            .filter(|v| !v.is_empty())
            .map_or_else(|| PathBuf::from(PMSET), PathBuf::from);
        Self { binary }
    }

    pub fn exists(&self) -> bool {
        self.binary.is_file()
    }

    fn run(&self, args: &[String]) -> Result<String, String> {
        let mut child = Command::new(&self.binary)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("cannot run {}: {e}", self.binary.display()))?;
        let pipe = |p: Option<Box<dyn Read + Send>>| {
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                if let Some(p) = p {
                    let _ = p.take(MAX_OUTPUT).read_to_end(&mut buf);
                }
                String::from_utf8_lossy(&buf).into_owned()
            })
        };
        let out = pipe(child.stdout.take().map(|p| Box::new(p) as _));
        let err = pipe(child.stderr.take().map(|p| Box::new(p) as _));
        let deadline = Instant::now() + TIMEOUT;
        let status = loop {
            match child.try_wait() {
                Ok(Some(s)) => break Some(s),
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20))
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
            }
        };
        let (out, err) = (
            out.join().unwrap_or_default(),
            err.join().unwrap_or_default(),
        );
        match status {
            None => Err(format!("pmset did not finish within {TIMEOUT:?}")),
            Some(s) if !s.success() => {
                let msg = err
                    .lines()
                    .chain(out.lines())
                    .find(|l| !l.trim().is_empty());
                Err(format!("pmset failed ({s}): {}", msg.unwrap_or("").trim()))
            }
            Some(_) => Ok(out),
        }
    }

    /// Read the power mode. `Ok(None)` when this Mac has none.
    pub fn read(&self) -> Result<Option<PowerModeState>, String> {
        let settings = self.run(&["-g".into()])?;
        // Capabilities only add High Power detection; a failure is not fatal.
        let caps = self.run(&["-g".into(), "cap".into()]).unwrap_or_default();
        Ok(parse(&settings, &caps))
    }

    /// Select `mode` on every power source. Needs root.
    pub fn set(&self, mechanism: Mechanism, mode: PowerMode) -> Result<(), String> {
        for args in write_args(mechanism, mode) {
            self.run(&args).map_err(|e| {
                if is_root() {
                    e
                } else {
                    format!("{e} (setting the power mode needs root: run with sudo)")
                }
            })?;
        }
        Ok(())
    }
}

fn is_root() -> bool {
    #[cfg(unix)]
    {
        // SAFETY: geteuid has no preconditions.
        unsafe { libc::geteuid() == 0 }
    }
    #[cfg(not(unix))]
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    const SONOMA_MBP: &str = "System-wide power settings:
Currently in use:
 standby              1
 Sleep On Power Button 1
 hibernatefile        /var/vm/sleepimage
 powernap             1
 lowpowermode         0
 powermode            0
 disksleep            10
";

    const AIR: &str = "System-wide power settings:
Currently in use:
 standby              1
 lowpowermode         1
 sleep                1
";

    #[test]
    fn powermode_key_wins_and_high_needs_a_capability() {
        let s = parse(SONOMA_MBP, "").unwrap();
        assert_eq!(s.mechanism, Mechanism::PowerMode);
        assert_eq!(s.current, Some(PowerMode::Automatic));
        assert_eq!(s.supported, vec![PowerMode::Automatic, PowerMode::Low]);
        let caps = "Capabilities for AC Power:\n displaysleep\n highpowermode\n";
        assert!(parse(SONOMA_MBP, caps)
            .unwrap()
            .supported
            .contains(&PowerMode::High));
        let high = SONOMA_MBP.replace("powermode            0", "powermode            2");
        let s = parse(&high, "").unwrap();
        assert_eq!(s.current, Some(PowerMode::High));
        assert!(s.supported.contains(&PowerMode::High));
    }

    #[test]
    fn low_power_mode_only_macs() {
        let s = parse(AIR, "").unwrap();
        assert_eq!(s.mechanism, Mechanism::LowPowerMode { high: false });
        assert_eq!(s.current, Some(PowerMode::Low));
        assert_eq!(s.supported, vec![PowerMode::Automatic, PowerMode::Low]);
    }

    #[test]
    fn no_power_mode_at_all() {
        assert_eq!(parse("System-wide power settings:\n standby 1\n", ""), None);
        assert_eq!(parse("", ""), None);
    }

    #[test]
    fn writes() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            write_args(Mechanism::PowerMode, PowerMode::High),
            vec![a(&["-a", "powermode", "2"])]
        );
        assert_eq!(
            write_args(Mechanism::LowPowerMode { high: true }, PowerMode::High),
            vec![
                a(&["-a", "lowpowermode", "0"]),
                a(&["-a", "highpowermode", "1"])
            ]
        );
        assert_eq!(
            write_args(Mechanism::LowPowerMode { high: false }, PowerMode::Low),
            vec![a(&["-a", "lowpowermode", "1"])]
        );
    }

    #[test]
    fn mode_names_round_trip() {
        for m in PowerMode::ALL {
            assert_eq!(PowerMode::parse(m.as_str()), Some(m));
        }
        assert_eq!(PowerMode::parse("turbo"), None);
    }

    #[cfg(unix)]
    #[test]
    fn runs_a_fake_pmset_and_reports_failures() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("plows-pmset-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let fake = dir.join("pmset");
        std::fs::write(
            &fake,
            "#!/bin/sh\nif [ \"$1\" = -g ] && [ -z \"$2\" ]; then printf ' lowpowermode 0\\n powermode 1\\n'; exit 0; fi\nif [ \"$1\" = -g ]; then exit 0; fi\necho 'not permitted' >&2; exit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let p = PmSet { binary: fake };
        let s = p.read().unwrap().unwrap();
        assert_eq!(s.current, Some(PowerMode::Low));
        let err = p
            .set(Mechanism::PowerMode, PowerMode::Automatic)
            .unwrap_err();
        assert!(err.contains("not permitted"), "{err}");
        let missing = PmSet {
            binary: dir.join("missing"),
        };
        assert!(!missing.exists());
        assert!(missing.read().is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
