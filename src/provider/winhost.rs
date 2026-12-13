//! On WSL, Linux sees the virtual machine, not the PC: about half the RAM, virtual disks, and
//! only its own CPU load. The Windows host's real figures come from PowerShell (CIM), sampled
//! on a background thread every few seconds, so the screen never waits for it.
//!
//! Each sample is one short PowerShell run (about 0.6 s; the first of a session can take
//! several seconds), never a process left running: if this app dies, nothing is left behind.

use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::caps::output_within;

/// What the host said last.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Host {
    /// Total and free physical memory, bytes.
    pub mem: Option<(u64, u64)>,
    /// Whole-machine CPU busy, percent.
    pub cpu: Option<f64>,
    /// Per drive ("C:"): read and write, bytes per second.
    pub io: HashMap<String, (f64, f64)>,
    /// Per drive ("C:"): the physical disk under it, "Samsung SSD 980 PRO 2TB (NVMe)".
    pub drives: HashMap<String, String>,
    /// Why there are no figures, if there are none.
    pub error: Option<String>,
    /// When the last sample landed.
    pub at: Option<Instant>,
}

/// Memory, CPU and per-drive I/O. The `Formatted` perf classes are already rates.
const SAMPLE: &str = r#"$ErrorActionPreference = "SilentlyContinue"
$o = Get-CimInstance Win32_OperatingSystem
"MEM|$($o.TotalVisibleMemorySize)|$($o.FreePhysicalMemory)"
$c = Get-CimInstance Win32_PerfFormattedData_PerfOS_Processor -Filter "Name='_Total'"
"CPU|$($c.PercentProcessorTime)"
Get-CimInstance Win32_PerfFormattedData_PerfDisk_LogicalDisk | Where-Object { $_.Name -match '^[A-Z]:$' } | ForEach-Object { "IO|$($_.Name)|$($_.DiskReadBytesPersec)|$($_.DiskWriteBytesPersec)" }"#;

/// Which physical disk each drive letter lives on. Asked once.
const DRIVES: &str = r#"$ErrorActionPreference = "SilentlyContinue"
Get-Partition | Where-Object DriveLetter | ForEach-Object { $d = Get-Disk -Number $_.DiskNumber; "DRIVE|$($_.DriveLetter)|$($d.FriendlyName)|$($d.BusType)" }"#;

/// Fold PowerShell's lines into `host`. Unknown or broken lines are skipped.
pub fn parse(text: &str, host: &mut Host) {
    for line in text.lines().map(|l| l.trim_end_matches('\r')) {
        let f: Vec<&str> = line.split('|').collect();
        match f.as_slice() {
            ["MEM", total, free] => {
                if let (Ok(t), Ok(fr)) = (total.parse::<u64>(), free.parse::<u64>()) {
                    host.mem = Some((t * 1024, fr * 1024)); // CIM reports KB
                }
            }
            ["CPU", pct] => host.cpu = pct.parse::<f64>().ok(),
            ["IO", drive, r, w] => {
                if let (Ok(r), Ok(w)) = (r.parse::<f64>(), w.parse::<f64>()) {
                    host.io.insert(drive.to_string(), (r, w));
                }
            }
            ["DRIVE", letter, model, bus] if !letter.is_empty() => {
                let shown = if bus.is_empty() {
                    model.trim().to_string()
                } else {
                    format!("{} ({bus})", model.trim())
                };
                host.drives
                    .insert(format!("{letter}:"), crate::provider::sanitize(&shown));
            }
            _ => {}
        }
    }
}

fn powershell() -> Option<String> {
    if crate::caps::in_path("powershell.exe") {
        return Some("powershell.exe".into());
    }
    let abs = "/mnt/c/Windows/System32/WindowsPowerShell/v1.0/powershell.exe";
    Path::new(abs).exists().then(|| abs.to_string())
}

fn run(ps: &str, script: &str) -> Result<String, String> {
    let out = output_within(
        Command::new(ps).args(["-NoProfile", "-NonInteractive", "-Command", script]),
        Duration::from_secs(20),
    )
    .map_err(|e| format!("PowerShell: {e}"))?;
    if !out.status.success() {
        return Err("PowerShell did not run".into());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The background sampler. Stops when dropped.
pub struct Sampler {
    pub state: Arc<Mutex<Host>>,
    stop: Arc<AtomicBool>,
}

const EVERY: Duration = Duration::from_secs(3);

impl Sampler {
    pub fn start() -> Self {
        let state: Arc<Mutex<Host>> = Arc::default();
        let stop: Arc<AtomicBool> = Arc::default();
        let (st, flag) = (state.clone(), stop.clone());
        std::thread::spawn(move || {
            let Some(ps) = powershell() else {
                if let Ok(mut h) = st.lock() {
                    h.error = Some("PowerShell not found (Windows interop off?)".into());
                }
                return;
            };
            if let Ok(text) = run(&ps, DRIVES)
                && let Ok(mut h) = st.lock()
            {
                parse(&text, &mut h);
            }
            while !flag.load(Ordering::Relaxed) {
                let got = run(&ps, SAMPLE);
                if let Ok(mut h) = st.lock() {
                    match got {
                        Ok(text) => {
                            parse(&text, &mut h);
                            h.error = None;
                            h.at = Some(Instant::now());
                        }
                        Err(e) => h.error = Some(e),
                    }
                }
                // Sleep in short steps, so leaving the panel stops the sampler promptly.
                let until = Instant::now() + EVERY;
                while Instant::now() < until && !flag.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        });
        Self { state, stop }
    }

    pub fn get(&self) -> Host {
        self.state.lock().map(|h| h.clone()).unwrap_or_default()
    }
}

impl Drop for Sampler {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// The Windows drives WSL mounted (drvfs): ("C:", "/mnt/c"), from /proc/mounts.
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub fn drvfs_drives(mounts: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = mounts
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            let (point, fstype, opts) = (*f.get(1)?, *f.get(2)?, *f.get(3)?);
            if fstype != "9p" || !opts.contains("aname=drvfs") {
                return None;
            }
            let path = opts.split(';').find_map(|o| o.strip_prefix("path="))?;
            // A drive letter (C:\), not a share (UNC\server\share).
            let mut c = path.chars();
            let (letter, colon) = (c.next()?, c.next()?);
            (letter.is_ascii_alphabetic() && colon == ':').then(|| {
                (
                    format!("{}:", letter.to_ascii_uppercase()),
                    point.to_string(),
                )
            })
        })
        .collect();
    out.sort();
    out.dedup_by(|a, b| a.0 == b.0);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn powershell_lines_become_figures() {
        let mut h = Host::default();
        parse(
            "MEM|66208008|49169608\r\nCPU|22\r\nIO|C:|89576836|46814\r\nIO|D:|0|0\r\n\
             DRIVE|D|Samsung SSD 980 PRO 2TB|NVMe\r\nnoise\r\nCPU|\r\n",
            &mut h,
        );
        assert_eq!(h.mem, Some((66208008 * 1024, 49169608 * 1024)));
        assert_eq!(h.cpu, None, "an empty CPU line means unknown, not 0");
        assert_eq!(h.io["C:"], (89576836.0, 46814.0));
        assert_eq!(h.drives["D:"], "Samsung SSD 980 PRO 2TB (NVMe)");
    }

    #[test]
    fn windows_drives_are_found_and_shares_are_not() {
        let mounts = r"C:\134 /mnt/c 9p rw,noatime,aname=drvfs;path=C:\;uid=1000 0 0
D:\134 /mnt/d 9p rw,noatime,aname=drvfs;path=D:\;uid=1000 0 0
\134\134nas\134x /mnt/net/nas/x 9p rw,aname=drvfs;path=UNC\nas\x;uid=1000 0 0
drivers /usr/lib/wsl/drivers 9p ro,aname=drivers;fmask=222 0 0
/dev/sdd / ext4 rw 0 0";
        assert_eq!(
            drvfs_drives(mounts),
            [
                ("C:".to_string(), "/mnt/c".to_string()),
                ("D:".to_string(), "/mnt/d".to_string())
            ]
        );
    }
}
