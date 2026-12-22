//! Performance: CPU, load, memory, swap, filesystems, disk I/O and network, read from /proc.
//!
//! Rows are resources. Each refresh is one sample; rates (CPU busy, bytes per second) are the
//! difference between two samples divided by the time that actually passed, not the time we
//! asked for, so a late tick or a Ctrl+R does not inflate a number. History is kept per row key
//! and drawn by the details pane (F9 Detail).
//!
//! Sampling happens only while the panel is on screen; that is when the tick refreshes it.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::CString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use ratatui::layout::Constraint;

use super::{ActionCtx, ActionDef, Column, Graph, Item, ItemKind, Nav, Outcome, Provider, Source};

/// Samples kept per series: ten minutes at the normal 1 s pace.
const HISTORY: usize = 600;
const METER: usize = 10;
const CORES_PER_ROW: usize = 4;

// ---------------------------------------------------------------------------------------------
// Parsing. Pure functions over the text of /proc files, so tests can feed them anything.

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CpuTimes {
    pub busy: u64,
    pub total: u64,
}

/// `/proc/stat`: the aggregate `cpu` line first, then `cpu0`, `cpu1`, ...
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub fn parse_stat(text: &str) -> Vec<CpuTimes> {
    text.lines()
        .filter(|l| l.starts_with("cpu"))
        .map(|l| {
            // user nice system idle iowait irq softirq steal (guest is already inside user).
            let v: Vec<u64> = l
                .split_whitespace()
                .skip(1)
                .take(8)
                .map(|x| x.parse().unwrap_or(0))
                .collect();
            let total: u64 = v.iter().sum();
            let idle = v.get(3).copied().unwrap_or(0) + v.get(4).copied().unwrap_or(0);
            CpuTimes {
                busy: total.saturating_sub(idle),
                total,
            }
        })
        .collect()
}

/// Busy fraction between two readings of the same CPU; None when no time passed.
pub fn busy_between(a: CpuTimes, b: CpuTimes) -> Option<f64> {
    let total = b.total.checked_sub(a.total)?;
    if total == 0 {
        return None;
    }
    let busy = b.busy.saturating_sub(a.busy);
    Some((busy as f64 / total as f64).clamp(0.0, 1.0))
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Mem {
    pub total: u64,
    pub available: u64,
    pub swap_total: u64,
    pub swap_free: u64,
}

/// `/proc/meminfo`, in bytes. "Used" is total minus available, as `free` reports it: cache
/// the kernel will hand back is not counted as used.
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub fn parse_meminfo(text: &str) -> Mem {
    let mut m = Mem::default();
    for l in text.lines() {
        let mut it = l.split_whitespace();
        let (Some(k), Some(v)) = (it.next(), it.next()) else {
            continue;
        };
        let bytes = v.parse::<u64>().unwrap_or(0) * 1024;
        match k {
            "MemTotal:" => m.total = bytes,
            "MemAvailable:" => m.available = bytes,
            "SwapTotal:" => m.swap_total = bytes,
            "SwapFree:" => m.swap_free = bytes,
            _ => {}
        }
    }
    m
}

pub fn parse_loadavg(text: &str) -> Option<[f64; 3]> {
    let v: Vec<f64> = text
        .split_whitespace()
        .take(3)
        .map(|x| x.parse().ok())
        .collect::<Option<_>>()?;
    v.try_into().ok()
}

/// `/proc/net/dev`: (interface, received bytes, sent bytes). Loopback is left out.
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub fn parse_net_dev(text: &str) -> Vec<(String, u64, u64)> {
    text.lines()
        .filter_map(|l| {
            let (name, rest) = l.split_once(':')?;
            let name = name.trim();
            if name == "lo" {
                return None;
            }
            let v: Vec<u64> = rest
                .split_whitespace()
                .map(|x| x.parse().unwrap_or(0))
                .collect();
            Some((name.to_string(), *v.first()?, *v.get(8)?))
        })
        .collect()
}

/// WSL and Docker leave a dozen links around that never carry anything. Show a link that is
/// not down and has moved at least one byte since boot.
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn link_worth_showing(name: &str, rx: u64, tx: u64) -> bool {
    if rx == 0 && tx == 0 {
        return false;
    }
    let state = fs::read_to_string(Path::new("/sys/class/net").join(name).join("operstate"));
    !matches!(state.as_deref().map(str::trim), Ok("down" | "notpresent"))
}

/// `/proc/diskstats`: (device, bytes read, bytes written) for whole disks. `is_disk` says
/// which names are disks (in practice: listed in /sys/block); partitions would count twice.
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub fn parse_diskstats(text: &str, is_disk: impl Fn(&str) -> bool) -> Vec<(String, u64, u64)> {
    text.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            let name = *f.get(2)?;
            if name.starts_with("loop") || name.starts_with("ram") || !is_disk(name) {
                return None;
            }
            let sectors = |i: usize| f.get(i).and_then(|x| x.parse::<u64>().ok());
            // Sectors are always 512 bytes here, whatever the device's real sector size.
            let (r, w) = (sectors(5)? * 512, sectors(9)? * 512);
            if r == 0 && w == 0 {
                return None; // never used since boot: an empty CD drive, a spare
            }
            Some((name.to_string(), r, w))
        })
        .collect()
}

/// The block device a mounted filesystem lives on, named as /proc/diskstats names it:
/// `/dev/sda1` → `sda1`, `/dev/mapper/vg-root` → `dm-0` (the link is followed).
pub fn device_name(dev: &str) -> Option<String> {
    let real = fs::canonicalize(dev).unwrap_or_else(|_| PathBuf::from(dev));
    Some(real.file_name()?.to_string_lossy().into_owned())
}

/// The whole disks under a device, from sysfs (`root` is /sys/class/block): a partition's
/// parent (sda1 → sda), the disks under a device-mapper volume (dm-0 → its slaves, and their
/// parents), else the device itself.
pub fn whole_disks(name: &str, root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut todo = vec![name.to_string()];
    let mut seen = HashSet::new();
    while let Some(n) = todo.pop() {
        if !seen.insert(n.clone()) {
            continue;
        }
        let at = root.join(&n);
        let slaves: Vec<String> = fs::read_dir(at.join("slaves"))
            .map(|d| {
                d.flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        if !slaves.is_empty() {
            todo.extend(slaves);
        } else if at.join("partition").exists() {
            // A partition's sysfs folder sits inside its disk's.
            if let Some(parent) = fs::canonicalize(&at).ok().and_then(|p| {
                p.parent()
                    .and_then(|d| d.file_name())
                    .map(|f| f.to_string_lossy().into_owned())
            }) {
                out.push(parent);
            }
        } else {
            out.push(n);
        }
    }
    out.sort();
    out.dedup();
    out
}

#[derive(Clone, Debug, PartialEq)]
pub struct Mount {
    pub device: String,
    pub point: String,
    pub fstype: String,
}

/// `/proc/mounts`: real block-device filesystems, one per device (bind mounts and the same
/// disk mounted twice show once). Snaps' squashfs loop images are left out.
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub fn parse_mounts(text: &str) -> Vec<Mount> {
    let mut seen = HashSet::new();
    text.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            let (dev, point, fstype) = (*f.first()?, *f.get(1)?, *f.get(2)?);
            if !dev.starts_with("/dev/") || dev.starts_with("/dev/loop") || fstype == "squashfs" {
                return None;
            }
            if !seen.insert(dev.to_string()) {
                return None;
            }
            Some(Mount {
                device: dev.to_string(),
                point: unescape_mount(point),
                fstype: fstype.to_string(),
            })
        })
        .collect()
}

/// /proc/mounts writes space, tab, newline and backslash as `\040` style octal.
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn unescape_mount(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\'
            && i + 3 < b.len()
            && b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c))
        {
            let v = (b[i + 1] - b'0') * 64 + (b[i + 2] - b'0') * 8 + (b[i + 3] - b'0');
            out.push(v);
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// (total, used, available) bytes, as `df` counts them.
fn statvfs(path: &str) -> Option<(u64, u64, u64)> {
    let c = CString::new(path).ok()?;
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c` is a valid C string and `s` a writable statvfs for the call's duration.
    if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
        return None;
    }
    let bs = s.f_frsize as u64;
    let total = s.f_blocks as u64 * bs;
    let used = (s.f_blocks as u64).saturating_sub(s.f_bfree as u64) * bs;
    let avail = s.f_bavail as u64 * bs;
    Some((total, used, avail))
}

// ---------------------------------------------------------------------------------------------
// Formatting.

/// Bytes in binary units, one decimal under 100: "512 B", "3.4 G", "120 G".
pub fn bytes(n: f64) -> String {
    let units = ["B", "K", "M", "G", "T", "P"];
    let mut v = n.max(0.0);
    let mut u = 0;
    while v >= 1024.0 && u < units.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 || v >= 100.0 {
        format!("{v:.0} {}", units[u])
    } else {
        format!("{v:.1} {}", units[u])
    }
}

fn rate(n: f64) -> String {
    format!("{}/s", bytes(n))
}

fn pct(f: f64) -> String {
    format!("{f:.0}%")
}

fn load_fmt(v: f64) -> String {
    format!("{v:.1}")
}

/// A text meter, `width` cells, with eighth-cell resolution.
pub fn meter(frac: f64, width: usize) -> String {
    const PART: [char; 8] = [' ', '▏', '▎', '▍', '▌', '▋', '▊', '▉'];
    let eighths = (frac.clamp(0.0, 1.0) * (width * 8) as f64).round() as usize;
    let mut s = "█".repeat(eighths / 8);
    if eighths / 8 < width {
        s.push(PART[eighths % 8]);
        s.push_str(&" ".repeat(width - eighths / 8 - 1));
    }
    s
}

/// Plain text colour until it matters: warn from 80 %, bad from 95 %.
fn kind_for(frac: Option<f64>) -> ItemKind {
    match frac {
        Some(f) if f >= 0.95 => ItemKind::Bad,
        Some(f) if f >= 0.80 => ItemKind::Warn,
        _ => ItemKind::File,
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct GpuReading {
    pub name: String,
    pub util_pct: f64,
    pub vram_used: u64,
    pub vram_total: u64,
    /// Primary GPU memory pool label: "VRAM" on discrete GPUs, "GTT" on unified AMD APUs.
    pub mem_label: String,
    /// Dedicated VRAM carve-out (used, total) when primary pool is unified GTT.
    pub carveout_vram: Option<(u64, u64)>,
    pub temp_c: Option<u32>,
    pub power_w: Option<f64>,
    pub power_limit_w: Option<f64>,
    pub clock_mhz: Option<u32>,
    /// Active GPU memory clock in MHz (`pp_dpm_mclk` on AMD).
    pub mem_clock_mhz: Option<u32>,
    /// Estimated peak memory bandwidth in GB/s for well-known GPUs/APUs.
    pub mem_bw_gbs: Option<f64>,
    /// Telemetry backend label ("nvidia-smi" or "amdgpu sysfs").
    pub source: String,
}

/// Static host compute & memory bandwidth profile shown in the Agent Bench cockpit.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HardwareSummary {
    pub cpu_model: String,
    pub ram_total_gib: f64,
    pub peak_mem_bw_gbs: Option<f64>,
}

/// Parse active `*` memory clock in MHz from `/sys/class/drm/card*/device/pp_dpm_mclk`.
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub fn parse_pp_dpm_mclk(text: &str) -> Option<u32> {
    text.lines()
        .find(|l| l.contains('*'))
        .and_then(|l| {
            l.split_whitespace()
                .find_map(|tok| tok.strip_suffix("Mhz").or_else(|| tok.strip_suffix("MHz")))
                .and_then(|n| n.parse::<u32>().ok())
        })
}

/// Conservative theoretical peak memory bandwidth (GB/s) for well-known local LLM hardware.
pub fn estimate_peak_mem_bw_gbs(gpu_name: &str, cpu_model: &str) -> Option<f64> {
    let g = gpu_name.to_ascii_lowercase();
    let c = cpu_model.to_ascii_lowercase();
    let combined = format!("{g} {c}");
    if combined.contains("rtx 5090") {
        Some(1792.0)
    } else if combined.contains("rtx 5080") {
        Some(960.0)
    } else if combined.contains("rtx 5070 ti") {
        Some(896.0)
    } else if combined.contains("rtx 5070") {
        Some(672.0)
    } else if combined.contains("rtx 4090") {
        Some(1008.0)
    } else if combined.contains("rtx 4080 super") {
        Some(736.0)
    } else if combined.contains("rtx 4080") {
        Some(717.0)
    } else if combined.contains("rtx 4070 ti super") {
        Some(672.0)
    } else if combined.contains("rtx 4070 ti") || combined.contains("rtx 4070 super") || combined.contains("rtx 4070") {
        Some(504.0)
    } else if combined.contains("rtx 4060 ti") {
        Some(288.0)
    } else if combined.contains("rtx 4060") {
        Some(272.0)
    } else if combined.contains("rtx 3090 ti") {
        Some(1008.0)
    } else if combined.contains("rtx 3090") {
        Some(936.0)
    } else if combined.contains("rtx 3080 ti") {
        Some(912.0)
    } else if combined.contains("rtx 3080") {
        Some(760.0)
    } else if combined.contains("rtx 3070 ti") {
        Some(608.0)
    } else if combined.contains("rtx 3070") || combined.contains("rtx 3060 ti") {
        Some(448.0)
    } else if combined.contains("rtx 3060") {
        Some(360.0)
    } else if combined.contains("rtx 6000 ada") {
        Some(960.0)
    } else if combined.contains("rtx a6000") {
        Some(768.0)
    } else if combined.contains("l40s") || combined.contains("l40") {
        Some(864.0)
    } else if combined.contains("7900 xtx") {
        Some(960.0)
    } else if combined.contains("7900 xt") {
        Some(800.0)
    } else if combined.contains("9070 xt") {
        Some(640.0)
    } else if combined.contains("ryzen ai max")
        || combined.contains("8060s")
        || combined.contains("8050s")
    {
        Some(256.0)
    } else if combined.contains("apple m5 max") {
        Some(546.0)
    } else if combined.contains("apple m5 pro") {
        Some(273.0)
    } else if combined.contains("apple m5") {
        Some(153.0)
    } else if combined.contains("apple m4 max") {
        Some(546.0)
    } else if combined.contains("apple m4 pro") {
        Some(273.0)
    } else if combined.contains("apple m4") {
        Some(120.0)
    } else if combined.contains("apple m3 ultra") || combined.contains("apple m2 ultra") {
        Some(800.0)
    } else if combined.contains("apple m3 max") || combined.contains("apple m2 max") {
        Some(400.0)
    } else if combined.contains("apple m3 pro") {
        Some(150.0)
    } else if combined.contains("apple m3") || combined.contains("apple m2") {
        Some(100.0)
    } else if combined.contains("apple m2 pro") || combined.contains("apple m1 pro") {
        Some(200.0)
    } else if combined.contains("apple m1 max") {
        Some(400.0)
    } else if combined.contains("apple m1") {
        Some(68.0)
    } else {
        None
    }
}

/// Probe static CPU + RAM + theoretical peak memory bandwidth once at startup.
pub fn probe_hardware_summary() -> HardwareSummary {
    let cpu_model = read_cpu_model_name();
    #[cfg(not(target_os = "macos"))]
    let ram_total_gib = fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("MemTotal:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|kb| kb.parse::<u64>().ok())
        })
        .map_or(0.0, |kb| (kb as f64) / (1024.0 * 1024.0));
    #[cfg(target_os = "macos")]
    let ram_total_gib = sysctl_str("hw.memsize")
        .and_then(|s| s.parse::<u64>().ok())
        .map_or(0.0, |b| (b as f64) / (1024.0 * 1024.0 * 1024.0));
    let peak_mem_bw_gbs = estimate_peak_mem_bw_gbs("", &cpu_model);
    HardwareSummary {
        cpu_model,
        ram_total_gib,
        peak_mem_bw_gbs,
    }
}

/// Parse `nvidia-smi --query-gpu=name,utilization.gpu,memory.used,memory.total,temperature.gpu,power.draw,power.limit,clocks.gr,clocks.mem --format=csv,noheader,nounits`.
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub fn parse_nvidia_smi(text: &str) -> Vec<GpuReading> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() {
                return None;
            }
            let c: Vec<&str> = line.split(',').map(str::trim).collect();
            if c.len() < 4 {
                return None;
            }
            let name = super::sanitize(c[0]);
            let util_pct = c[1].parse::<f64>().ok()?.clamp(0.0, 100.0);
            let used_mib = c[2].parse::<f64>().ok()?;
            let total_mib = c[3].parse::<f64>().ok()?;
            let temp_c = c
                .get(4)
                .and_then(|s| s.parse::<f64>().ok())
                .map(|v| v.round() as u32);
            let power_w = c.get(5).and_then(|s| s.parse::<f64>().ok());
            let power_limit_w = c.get(6).and_then(|s| s.parse::<f64>().ok());
            let clock_mhz = c
                .get(7)
                .and_then(|s| s.parse::<f64>().ok())
                .filter(|&v| v > 0.0)
                .map(|v| v.round() as u32);
            let mem_clock_mhz = c
                .get(8)
                .and_then(|s| s.parse::<f64>().ok())
                .filter(|&v| v > 0.0)
                .map(|v| v.round() as u32);
            let mem_bw_gbs = estimate_peak_mem_bw_gbs(&name, "");
            Some(GpuReading {
                name,
                util_pct,
                vram_used: (used_mib.max(0.0) * 1024.0 * 1024.0) as u64,
                vram_total: (total_mib.max(0.0) * 1024.0 * 1024.0) as u64,
                mem_label: "VRAM".into(),
                carveout_vram: None,
                temp_c,
                power_w,
                power_limit_w,
                clock_mhz,
                mem_clock_mhz,
                mem_bw_gbs,
                source: "nvidia-smi".into(),
            })
        })
        .collect()
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
fn read_u64_sysfs(path: &Path) -> Option<u64> {
    fs::read_to_string(path).ok()?.trim().parse::<u64>().ok()
}

fn read_cpu_model_name() -> String {
    #[cfg(target_os = "macos")]
    {
        sysctl_str("machdep.cpu.brand_string")
            .map(|v| super::sanitize(&v))
            .unwrap_or_default()
    }
    #[cfg(not(target_os = "macos"))]
    fs::read_to_string("/proc/cpuinfo")
        .ok()
        .and_then(|t| {
            t.lines()
                .find(|l| l.starts_with("model name"))
                .and_then(|l| l.split_once(':'))
                .map(|(_, v)| super::sanitize(v.trim()))
        })
        .unwrap_or_default()
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
fn extract_apu_radeon_name(cpu_model: &str) -> Option<String> {
    // e.g. "AMD RYZEN AI MAX+ 395 w/ Radeon 8060S" -> "AMD Radeon 8060S"
    let idx = cpu_model.find("Radeon")?;
    let tail = cpu_model[idx..].trim();
    if tail.is_empty() {
        return None;
    }
    Some(format!("AMD {}", super::sanitize(tail)))
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
fn lspci_gpu_name(slot: &str) -> Option<String> {
    let o = crate::caps::output_within(
        Command::new("lspci").args(["-s", slot]),
        Duration::from_secs(1),
    )
    .ok()?;
    if !o.status.success() {
        return None;
    }
    let line = String::from_utf8_lossy(&o.stdout);
    let after_colon = line.split_once(": ")?.1.trim();
    let cleaned = after_colon
        .trim_start_matches("Advanced Micro Devices, Inc. [AMD/ATI]")
        .trim();
    if cleaned.is_empty() {
        None
    } else {
        Some(format!("AMD {}", super::sanitize(cleaned)))
    }
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
fn is_amdgpu_card_dir(dev: &Path) -> bool {
    if let Ok(vendor) = fs::read_to_string(dev.join("vendor"))
        && vendor.trim().eq_ignore_ascii_case("0x1002")
    {
        return dev.join("gpu_busy_percent").exists()
            || dev.join("mem_info_vram_total").exists()
            || dev.join("mem_info_gtt_total").exists();
    }
    if let Ok(uevent) = fs::read_to_string(dev.join("uevent"))
        && uevent.lines().any(|l| l.trim() == "DRIVER=amdgpu")
    {
        return true;
    }
    false
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
fn find_amdgpu_hwmon(dev: &Path) -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = fs::read_dir(dev.join("hwmon"))
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    for d in &dirs {
        if fs::read_to_string(d.join("name"))
            .map(|s| s.trim() == "amdgpu")
            .unwrap_or(false)
        {
            return Some(d.clone());
        }
    }
    dirs.into_iter().next()
}

#[derive(Clone, Debug)]
#[cfg_attr(target_os = "macos", allow(dead_code))]
struct AmdGpuDevice {
    dev_dir: PathBuf,
    hwmon_dir: Option<PathBuf>,
    name: String,
    peak_mem_bw_gbs: Option<f64>,
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
fn discover_amdgpu_devices(drm_root: &Path, cpu_model: &str, allow_lspci: bool) -> Vec<AmdGpuDevice> {
    let mut entries: Vec<PathBuf> = fs::read_dir(drm_root)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| {
                    n.starts_with("card") && n.len() > 4 && n[4..].bytes().all(|b| b.is_ascii_digit())
                })
        })
        .collect();
    entries.sort();

    let mut out = Vec::new();
    for card in entries {
        let dev = card.join("device");
        if !dev.is_dir() || !is_amdgpu_card_dir(&dev) {
            continue;
        }
        let vram_total = read_u64_sysfs(&dev.join("mem_info_vram_total")).unwrap_or(0);
        let gtt_total = read_u64_sysfs(&dev.join("mem_info_gtt_total")).unwrap_or(0);
        let is_apu = gtt_total > vram_total.saturating_mul(2);

        let name = fs::read_to_string(dev.join("product_name"))
            .ok()
            .map(|s| super::sanitize(s.trim()))
            .filter(|s| !s.is_empty())
            .or_else(|| is_apu.then(|| extract_apu_radeon_name(cpu_model)).flatten())
            .or_else(|| {
                if !allow_lspci {
                    return None;
                }
                let uevent = fs::read_to_string(dev.join("uevent")).ok()?;
                let slot = uevent
                    .lines()
                    .find_map(|l| l.strip_prefix("PCI_SLOT_NAME="))?
                    .trim();
                lspci_gpu_name(slot)
            })
            .unwrap_or_else(|| "AMD Radeon GPU".into());

        let hwmon_dir = find_amdgpu_hwmon(&dev);
        let peak_mem_bw_gbs = estimate_peak_mem_bw_gbs(&name, cpu_model);

        out.push(AmdGpuDevice {
            dev_dir: dev,
            hwmon_dir,
            name,
            peak_mem_bw_gbs,
        });
    }
    out
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
fn sample_amdgpu_device(card: &AmdGpuDevice) -> Option<GpuReading> {
    let dev = &card.dev_dir;
    let util_pct = read_u64_sysfs(&dev.join("gpu_busy_percent"))
        .map(|v| (v as f64).clamp(0.0, 100.0))
        .unwrap_or(0.0);
    let vram_used = read_u64_sysfs(&dev.join("mem_info_vram_used")).unwrap_or(0);
    let vram_total = read_u64_sysfs(&dev.join("mem_info_vram_total")).unwrap_or(0);
    let gtt_used = read_u64_sysfs(&dev.join("mem_info_gtt_used")).unwrap_or(0);
    let gtt_total = read_u64_sysfs(&dev.join("mem_info_gtt_total")).unwrap_or(0);

    // Unified AMD APUs (e.g. Strix Halo) have a tiny fixed VRAM carve-out (512 MiB) and expose
    // the real usable GPU pool via GTT (48 GiB). Discrete AMD cards use dedicated VRAM.
    let (mem_used, mem_total, mem_label, carveout_vram) = if gtt_total > vram_total.saturating_mul(2)
    {
        let carve = (vram_total > 0).then_some((vram_used, vram_total));
        (gtt_used, gtt_total, "GTT".to_string(), carve)
    } else {
        (vram_used, vram_total, "VRAM".to_string(), None)
    };

    let hwmon = card
        .hwmon_dir
        .clone()
        .or_else(|| find_amdgpu_hwmon(dev));
    let temp_c = hwmon
        .as_deref()
        .and_then(|h| read_u64_sysfs(&h.join("temp1_input")))
        .map(|mc| (mc as f64 / 1000.0).round() as u32);
    let power_w = hwmon
        .as_deref()
        .and_then(|h| {
            read_u64_sysfs(&h.join("power1_average"))
                .or_else(|| read_u64_sysfs(&h.join("power1_input")))
        })
        .map(|uw| uw as f64 / 1_000_000.0);
    let power_limit_w = hwmon
        .as_deref()
        .and_then(|h| read_u64_sysfs(&h.join("power1_cap")))
        .filter(|&uw| uw > 0)
        .map(|uw| uw as f64 / 1_000_000.0);
    let clock_mhz = hwmon
        .as_deref()
        .and_then(|h| read_u64_sysfs(&h.join("freq1_input")))
        .filter(|&hz| hz > 0)
        .map(|hz| (hz / 1_000_000) as u32);
    let mem_clock_mhz = fs::read_to_string(dev.join("pp_dpm_mclk"))
        .ok()
        .and_then(|s| parse_pp_dpm_mclk(&s));
    let mem_bw_gbs = card.peak_mem_bw_gbs;

    Some(GpuReading {
        name: card.name.clone(),
        util_pct,
        vram_used: mem_used,
        vram_total: mem_total,
        mem_label,
        carveout_vram,
        temp_c,
        power_w,
        power_limit_w,
        clock_mhz,
        mem_clock_mhz,
        mem_bw_gbs,
        source: "amdgpu sysfs".into(),
    })
}

/// Read all AMD GPUs from a DRM sysfs root (pure filesystem read, testable with tempdirs).
#[cfg(test)]
pub fn read_amdgpu_sysfs(drm_root: &Path, cpu_model: &str) -> Vec<GpuReading> {
    discover_amdgpu_devices(drm_root, cpu_model, false)
        .iter()
        .filter_map(sample_amdgpu_device)
        .collect()
}

#[cfg(not(target_os = "macos"))]
fn query_nvidia_smi_exe(exe: &str) -> Option<Vec<GpuReading>> {
    let o = crate::caps::output_within(
        Command::new(exe).args([
            "--query-gpu=name,utilization.gpu,memory.used,memory.total,temperature.gpu,power.draw,power.limit,clocks.gr,clocks.mem",
            "--format=csv,noheader,nounits",
        ]),
        Duration::from_secs(2),
    )
    .ok()?;
    if !o.status.success() {
        return None;
    }
    let parsed = parse_nvidia_smi(&String::from_utf8_lossy(&o.stdout));
    (!parsed.is_empty()).then_some(parsed)
}

#[cfg(not(target_os = "macos"))]
fn find_nvidia_smi() -> Option<(&'static str, Vec<GpuReading>)> {
    for exe in ["nvidia-smi", "/usr/lib/wsl/lib/nvidia-smi"] {
        if let Some(parsed) = query_nvidia_smi_exe(exe) {
            return Some((exe, parsed));
        }
    }
    None
}

/// Extract a quoted string value for `"key" = "value"` inside an `ioreg` block.
#[cfg(any(target_os = "macos", test))]
fn ioreg_str_prop(block: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\" = \"");
    let start = block.find(&needle)? + needle.len();
    let tail = &block[start..];
    let end = tail.find('"')?;
    let val = tail[..end].trim();
    (!val.is_empty()).then(|| super::sanitize(val))
}

/// Extract an unsigned integer for `"key" = 123` or `"key"=123` inside an `ioreg` block/dict.
#[cfg(any(target_os = "macos", test))]
fn ioreg_u64_prop(text: &str, key: &str) -> Option<u64> {
    for needle in [format!("\"{key}\" = "), format!("\"{key}\"=") ] {
        if let Some(pos) = text.find(&needle) {
            let tail = text[pos + needle.len()..].trim_start();
            let digits: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(v) = digits.parse::<u64>() {
                return Some(v);
            }
        }
    }
    None
}

/// Parse `ioreg -r -d 1 -c IOAccelerator` output into Apple Silicon `GpuReading` entries.
#[cfg(any(target_os = "macos", test))]
pub fn parse_apple_ioaccelerator(
    text: &str,
    total_ram_bytes: u64,
    cpu_model: &str,
) -> Vec<GpuReading> {
    let mut out = Vec::new();
    for block in text.split("+-o ").skip(1) {
        let Some(stats_pos) = block.find("\"PerformanceStatistics\"") else {
            continue;
        };
        let stats_line = block[stats_pos..].lines().next().unwrap_or("");
        let util = ioreg_u64_prop(stats_line, "Device Utilization %")
            .or_else(|| ioreg_u64_prop(stats_line, "Renderer Utilization %"));
        let mem_in_use = ioreg_u64_prop(stats_line, "In use system memory")
            .filter(|&v| v > 0)
            .or_else(|| ioreg_u64_prop(stats_line, "Alloc system memory"))
            .unwrap_or(0);
        if util.is_none() && mem_in_use == 0 {
            continue;
        }
        let base_model = ioreg_str_prop(block, "model")
            .filter(|m| !m.is_empty())
            .or_else(|| (!cpu_model.is_empty()).then(|| cpu_model.to_string()))
            .unwrap_or_else(|| "Apple GPU".into());
        let name = match ioreg_u64_prop(block, "gpu-core-count") {
            Some(cores) if cores > 0 && !base_model.to_ascii_lowercase().contains("core") => {
                format!("{base_model} ({cores}-core)")
            }
            _ => base_model,
        };
        let mem_bw_gbs = estimate_peak_mem_bw_gbs(&name, cpu_model);
        out.push(GpuReading {
            name,
            util_pct: (util.unwrap_or(0) as f64).clamp(0.0, 100.0),
            vram_used: mem_in_use,
            vram_total: total_ram_bytes,
            mem_label: "Unified".into(),
            carveout_vram: None,
            temp_c: None,
            power_w: None,
            power_limit_w: None,
            clock_mhz: None,
            mem_clock_mhz: None,
            mem_bw_gbs,
            source: "IOAccelerator".into(),
        });
    }
    out
}

#[cfg(target_os = "macos")]
fn query_apple_gpus(total_ram_bytes: u64, cpu_model: &str) -> Vec<GpuReading> {
    let Ok(o) = crate::caps::output_within(
        Command::new("/usr/sbin/ioreg").args(["-r", "-d", "1", "-c", "IOAccelerator"]),
        Duration::from_secs(2),
    ) else {
        return Vec::new();
    };
    if !o.status.success() {
        return Vec::new();
    }
    parse_apple_ioaccelerator(&String::from_utf8_lossy(&o.stdout), total_ram_bytes, cpu_model)
}

/// Parse `ioreg -r -l -c IOBlockStorageDriver -d 2` output into `bsd_name -> (read_bytes, write_bytes)`.
#[cfg(any(target_os = "macos", test))]
pub fn parse_macos_block_storage_io(text: &str) -> HashMap<String, (u64, u64)> {
    let mut out = HashMap::new();
    for block in text.split("+-o IOBlockStorageDriver").skip(1) {
        let Some(stats_pos) = block.find("\"Statistics\"") else {
            continue;
        };
        let stats_line = block[stats_pos..].lines().next().unwrap_or("");
        let read_bytes = ioreg_u64_prop(stats_line, "Bytes (Read)").unwrap_or(0);
        let write_bytes = ioreg_u64_prop(stats_line, "Bytes (Write)").unwrap_or(0);
        if let Some(bsd) = ioreg_str_prop(block, "BSD Name") {
            out.insert(bsd, (read_bytes, write_bytes));
        }
    }
    out
}

#[cfg(target_os = "macos")]
fn read_macos_disks() -> HashMap<String, (u64, u64)> {
    let Ok(o) = crate::caps::output_within(
        Command::new("/usr/sbin/ioreg").args(["-r", "-l", "-c", "IOBlockStorageDriver", "-d", "2"]),
        Duration::from_secs(2),
    ) else {
        return HashMap::new();
    };
    if !o.status.success() {
        return HashMap::new();
    }
    parse_macos_block_storage_io(&String::from_utf8_lossy(&o.stdout))
}

/// Match a mounted device path (e.g. `/dev/nvme0n1p2` on Linux or `/dev/disk3s1s1` on macOS)
/// to a key present in `disks`.
fn match_mount_disk(
    device: &str,
    point: &str,
    disks: &HashMap<String, (u64, u64)>,
) -> Option<String> {
    if let Some(d) = device_name(device) {
        if disks.contains_key(&d) {
            return Some(d);
        }
        // macOS partitions/APFS volumes look like `disk4s1` or `disk3s1s1` -> whole disk `disk4`/`disk3`.
        if let Some(rest) = d.strip_prefix("disk")
            && let Some(idx) = rest.find('s')
            && idx > 0
            && rest[..idx].bytes().all(|b| b.is_ascii_digit())
        {
            let whole = format!("disk{}", &rest[..idx]);
            if disks.contains_key(&whole) {
                return Some(whole);
            }
        }
    }
    // macOS root `/` lives on a synthesized APFS container (`disk3s1s1`) backed by physical `disk0`.
    if point == "/" && disks.contains_key("disk0") {
        return Some("disk0".into());
    }
    None
}

struct CachedGpuTopology {
    #[cfg(not(target_os = "macos"))]
    nv_exe: Option<&'static str>,
    #[cfg(not(target_os = "macos"))]
    amd_cards: Vec<AmdGpuDevice>,
    #[cfg(target_os = "macos")]
    has_apple_gpu: bool,
    #[cfg(target_os = "macos")]
    apple_ram_bytes: u64,
    #[cfg(target_os = "macos")]
    cpu_model: String,
}

fn gpu_topology() -> (&'static CachedGpuTopology, Option<Vec<GpuReading>>) {
    use std::sync::OnceLock;
    static TOPO: OnceLock<CachedGpuTopology> = OnceLock::new();
    let mut initial = None;
    let topo = TOPO.get_or_init(|| {
        let cpu_model = read_cpu_model_name();
        #[cfg(target_os = "macos")]
        {
            let apple_ram_bytes = sysctl_str("hw.memsize")
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            let apple = query_apple_gpus(apple_ram_bytes, &cpu_model);
            let has_apple_gpu = !apple.is_empty();
            if has_apple_gpu {
                initial = Some(apple);
            }
            CachedGpuTopology {
                has_apple_gpu,
                apple_ram_bytes,
                cpu_model,
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let nv = find_nvidia_smi();
            let nv_exe = nv.as_ref().map(|(exe, _)| *exe);
            initial = nv.map(|(_, readings)| readings);
            let amd_cards = discover_amdgpu_devices(Path::new("/sys/class/drm"), &cpu_model, true);
            CachedGpuTopology { nv_exe, amd_cards }
        }
    });
    (topo, initial)
}

fn sample_cached_gpus(topo: &CachedGpuTopology, pre_sampled: Option<Vec<GpuReading>>) -> Vec<GpuReading> {
    #[cfg(target_os = "macos")]
    {
        if let Some(apple) = pre_sampled {
            return apple;
        }
        if topo.has_apple_gpu {
            query_apple_gpus(topo.apple_ram_bytes, &topo.cpu_model)
        } else {
            Vec::new()
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let mut gpus = match pre_sampled {
            Some(nv) => nv,
            None => topo
                .nv_exe
                .and_then(query_nvidia_smi_exe)
                .unwrap_or_default(),
        };
        for card in &topo.amd_cards {
            if let Some(r) = sample_amdgpu_device(card) {
                gpus.push(r);
            }
        }
        gpus
    }
}

/// One-shot GPU status query across NVIDIA (`nvidia-smi`), AMD (`amdgpu` sysfs), and Apple Silicon (`IOAccelerator`).
pub fn query_gpus_now() -> Vec<GpuReading> {
    let (topo, first) = gpu_topology();
    sample_cached_gpus(topo, first)
}

struct SharedGpuState {
    latest: Mutex<Vec<GpuReading>>,
    demand: (Mutex<Option<Instant>>, std::sync::Condvar),
}

fn shared_gpu_worker() -> &'static Arc<SharedGpuState> {
    use std::sync::{Condvar, OnceLock};
    static WORKER: OnceLock<Arc<SharedGpuState>> = OnceLock::new();
    WORKER.get_or_init(|| {
        let (topo, first) = gpu_topology();
        let initial = sample_cached_gpus(topo, first);
        let state = Arc::new(SharedGpuState {
            latest: Mutex::new(initial),
            demand: (Mutex::new(Some(Instant::now())), Condvar::new()),
        });
        #[cfg(target_os = "macos")]
        let has_gpu = topo.has_apple_gpu;
        #[cfg(not(target_os = "macos"))]
        let has_gpu = topo.nv_exe.is_some() || !topo.amd_cards.is_empty();
        if has_gpu {
            let st = Arc::clone(&state);
            let _ = std::thread::Builder::new()
                .name("gpu-sampler".into())
                .spawn(move || {
                    loop {
                        // Sleep on Condvar with zero CPU/wakeups whenever no panel has asked for
                        // GPU readings in the last 5 seconds (e.g. while browsing Files or stashed Agent).
                        let (lock, cv) = &st.demand;
                        if let Ok(mut last_req) = lock.lock() {
                            while last_req.is_none_or(|t| t.elapsed() >= Duration::from_secs(5)) {
                                *last_req = None;
                                last_req = cv.wait(last_req).unwrap_or_else(|e| e.into_inner());
                            }
                            let _ = cv.wait_timeout(last_req, Duration::from_secs(2));
                        }
                        let next = sample_cached_gpus(topo, None);
                        if !next.is_empty()
                            && let Ok(mut g) = st.latest.lock()
                        {
                            *g = next;
                        }
                    }
                });
        }
        state
    })
}

/// Shared background GPU sampler: deduplicates concurrent `Performance` & `Agent` readers onto
/// one demand-driven worker thread that parks cleanly when idle.
pub(crate) struct GpuSampler {
    shared: &'static Arc<SharedGpuState>,
}

impl GpuSampler {
    pub(crate) fn start() -> Self {
        let shared = shared_gpu_worker();
        let (lock, cv) = &shared.demand;
        if let Ok(mut last_req) = lock.lock() {
            *last_req = Some(Instant::now());
            cv.notify_one();
        }
        Self { shared }
    }

    pub(crate) fn get(&self) -> Vec<GpuReading> {
        let (lock, cv) = &self.shared.demand;
        if let Ok(mut last_req) = lock.lock() {
            let was_asleep = last_req.is_none();
            *last_req = Some(Instant::now());
            if was_asleep {
                cv.notify_one();
            }
        }
        self.shared
            .latest
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }
}

// ---------------------------------------------------------------------------------------------
// The provider.

struct Sample {
    at: Instant,
    cpu: Vec<CpuTimes>,
    disks: HashMap<String, (u64, u64)>,
    net: HashMap<String, (u64, u64)>,
}

/// What the graph for a row draws.
struct GraphSpec {
    series: Vec<(&'static str, String)>,
    max: Max,
    fmt: fn(f64) -> String,
}

enum Max {
    Fixed(f64),
    /// At least this, or the highest sample seen, with headroom.
    Peak(f64),
}

struct Row {
    details: Vec<(String, String)>,
    status: String,
    /// None for section headers.
    graph: Option<GraphSpec>,
    /// Per-core meters: all cores on the CPU row, a group on a Cores row.
    bars: Option<std::ops::Range<usize>>,
    /// Storage rows: their columns in the Space view and in the I/O view (F4 switches).
    views: Option<[Vec<String>; 2]>,
}

pub struct PerfProvider {
    items: Vec<Item>,
    rows: Vec<Row>,
    prev: Option<Sample>,
    hist: HashMap<String, VecDeque<f64>>,
    cores: Vec<Option<f64>>,
    cpu_model: String,
    /// F4: Storage rows show I/O instead of space.
    io_view: bool,
    /// Running in WSL: the Linux figures are the VM's, and the Windows host gets its own section.
    wsl: bool,
    /// The Windows host's figures, sampled in the background (WSL only).
    host: Option<super::winhost::Sampler>,
    /// Tests: host figures given instead of sampled.
    host_fixture: Option<super::winhost::Host>,
    /// Windows drives as WSL mounted them: ("C:", "/mnt/c").
    drives: Vec<(String, String)>,
    /// NVIDIA GPU figures sampled in the background (when `nvidia-smi` is available).
    gpu: Option<GpuSampler>,
    /// Tests: GPU readings given instead of running `nvidia-smi`.
    gpu_fixture: Option<Vec<GpuReading>>,
}

/// Parse macOS `vm_stat` output + total RAM bytes into `Mem` (leaving swap zeroed for caller).
#[cfg(any(target_os = "macos", test))]
pub fn parse_macos_vm_stat(text: &str, total_bytes: u64) -> Mem {
    let mut page_size: u64 = 16384;
    let mut active = 0u64;
    let mut wired = 0u64;
    let mut compressed = 0u64;
    for line in text.lines() {
        if let Some(rest) = line.split("page size of ").nth(1)
            && let Some(num) = rest.split_whitespace().next()
            && let Ok(ps) = num.parse::<u64>()
        {
            page_size = ps;
            continue;
        }
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        let pages = v
            .trim()
            .trim_end_matches('.')
            .parse::<u64>()
            .unwrap_or(0);
        match k.trim() {
            "Pages active" => active = pages,
            "Pages wired down" => wired = pages,
            "Pages occupied by compressor" => compressed = pages,
            _ => {}
        }
    }
    let used = (active + wired + compressed).saturating_mul(page_size);
    Mem {
        total: total_bytes,
        available: total_bytes.saturating_sub(used),
        swap_total: 0,
        swap_free: 0,
    }
}

/// Parse macOS `sysctl -n vm.swapusage` (e.g. `total = 2048.00M  used = 512.00M  free = 1536.00M`).
#[cfg(any(target_os = "macos", test))]
pub fn parse_macos_swapusage(text: &str) -> (u64, u64) {
    let parse_mb = |key: &str| -> u64 {
        let Some(after) = text.split(key).nth(1) else {
            return 0;
        };
        let tok = after.split_whitespace().next().unwrap_or("");
        let (num, mult) = if let Some(n) = tok.strip_suffix('G') {
            (n, 1024.0 * 1024.0 * 1024.0)
        } else if let Some(n) = tok.strip_suffix('M') {
            (n, 1024.0 * 1024.0)
        } else if let Some(n) = tok.strip_suffix('K') {
            (n, 1024.0)
        } else {
            (tok, 1.0)
        };
        (num.parse::<f64>().unwrap_or(0.0) * mult) as u64
    };
    (parse_mb("total = "), parse_mb("free = "))
}

#[cfg(target_os = "macos")]
fn sysctl_str(name: &str) -> Option<String> {
    let out = crate::caps::output_within(
        Command::new("sysctl").args(["-n", name]),
        Duration::from_secs(1),
    )
    .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
}

#[cfg(target_os = "macos")]
pub(crate) fn read_macos_mem() -> Mem {
    let total = sysctl_str("hw.memsize")
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    let vm_text = crate::caps::output_within(&mut Command::new("vm_stat"), Duration::from_secs(1))
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    let mut mem = parse_macos_vm_stat(&vm_text, total);
    if let Some(swap) = sysctl_str("vm.swapusage") {
        let (st, sf) = parse_macos_swapusage(&swap);
        mem.swap_total = st;
        mem.swap_free = sf;
    }
    mem
}

#[cfg(target_os = "macos")]
pub(crate) fn read_macos_loadavg() -> Option<[f64; 3]> {
    let raw = sysctl_str("vm.loadavg")?;
    let trimmed = raw.trim_matches(&['{', '}', ' '][..]);
    parse_loadavg(trimmed)
}

/// Summary tuple `(loadavg_str, mem_total_mb, mem_avail_mb, swap_total_mb, swap_free_mb)` for tools.
#[cfg(target_os = "macos")]
pub fn macos_system_summary() -> (String, u64, u64, u64, u64) {
    let loadavg = read_macos_loadavg()
        .map(|l| format!("{:.2} {:.2} {:.2}", l[0], l[1], l[2]))
        .unwrap_or_default();
    let m = read_macos_mem();
    (
        loadavg,
        m.total / (1024 * 1024),
        m.available / (1024 * 1024),
        m.swap_total / (1024 * 1024),
        m.swap_free / (1024 * 1024),
    )
}

#[cfg(target_os = "macos")]
pub(crate) fn read_macos_cpu_times() -> Vec<CpuTimes> {
    const PROCESSOR_CPU_LOAD_INFO: libc::c_int = 2;
    const CPU_STATE_USER: usize = 0;
    const CPU_STATE_SYSTEM: usize = 1;
    const CPU_STATE_IDLE: usize = 2;
    const CPU_STATE_NICE: usize = 3;
    const CPU_STATE_MAX: usize = 4;

    unsafe extern "C" {
        fn mach_host_self() -> u32;
        fn host_processor_info(
            host: u32,
            flavor: libc::c_int,
            out_processor_count: *mut u32,
            out_processor_info: *mut *mut i32,
            out_processor_info_cnt: *mut u32,
        ) -> i32;
        fn vm_deallocate(target_task: u32, address: usize, size: usize) -> i32;
    }

    let mut num_cpus: u32 = 0;
    let mut info_ptr: *mut i32 = std::ptr::null_mut();
    let mut info_cnt: u32 = 0;
    // SAFETY: `host_processor_info` allocates `info_ptr` of `info_cnt` i32s on success (rc == 0),
    // which we always release with `vm_deallocate` before returning.
    let rc = unsafe {
        host_processor_info(
            mach_host_self(),
            PROCESSOR_CPU_LOAD_INFO,
            &mut num_cpus,
            &mut info_ptr,
            &mut info_cnt,
        )
    };
    if rc != 0 || info_ptr.is_null() || num_cpus == 0 {
        let ncores = sysctl_str("hw.ncpu")
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(1)
            .clamp(1, 256);
        return vec![CpuTimes::default(); ncores + 1];
    }
    let count = (num_cpus as usize).min(info_cnt as usize / CPU_STATE_MAX);
    // SAFETY: `info_ptr` is valid for `info_cnt` elements until `vm_deallocate`.
    let slice = unsafe { std::slice::from_raw_parts(info_ptr, count * CPU_STATE_MAX) };
    let mut cores = Vec::with_capacity(count + 1);
    let mut agg_busy = 0u64;
    let mut agg_total = 0u64;
    cores.push(CpuTimes::default());
    for i in 0..count {
        let base = i * CPU_STATE_MAX;
        let user = slice[base + CPU_STATE_USER] as u32 as u64;
        let sys = slice[base + CPU_STATE_SYSTEM] as u32 as u64;
        let idle = slice[base + CPU_STATE_IDLE] as u32 as u64;
        let nice = slice[base + CPU_STATE_NICE] as u32 as u64;
        let busy = user + sys + nice;
        let total = busy + idle;
        agg_busy += busy;
        agg_total += total;
        cores.push(CpuTimes { busy, total });
    }
    cores[0] = CpuTimes {
        busy: agg_busy,
        total: agg_total,
    };
    let byte_len = (info_cnt as usize) * std::mem::size_of::<i32>();
    // SAFETY: releases the Mach VM buffer returned by `host_processor_info`.
    #[allow(deprecated)]
    unsafe {
        vm_deallocate(libc::mach_task_self(), info_ptr as usize, byte_len);
    }
    cores
}

#[cfg(target_os = "macos")]
fn read_macos_local_mounts() -> Vec<Mount> {
    let mut mounts = vec![Mount {
        device: "/dev/disk0".into(),
        point: "/".into(),
        fstype: "apfs".into(),
    }];
    if let Ok(o) = crate::caps::output_within(&mut Command::new("mount"), Duration::from_secs(1)) {
        let text = String::from_utf8_lossy(&o.stdout);
        for line in text.lines() {
            let Some((dev, rest)) = line.split_once(" on ") else {
                continue;
            };
            let Some((point, opts)) = rest.rsplit_once(" (") else {
                continue;
            };
            let fstype = opts.split(',').next().unwrap_or("").trim();
            if dev.starts_with("/dev/")
                && (point == "/" || point.starts_with("/Volumes/"))
                && !matches!(fstype, "devfs" | "autofs")
            {
                if point == "/" {
                    mounts[0] = Mount {
                        device: dev.to_string(),
                        point: "/".into(),
                        fstype: fstype.to_string(),
                    };
                } else {
                    mounts.push(Mount {
                        device: dev.to_string(),
                        point: point.to_string(),
                        fstype: fstype.to_string(),
                    });
                }
            }
        }
    }
    mounts
}

impl PerfProvider {
    pub fn new() -> Result<Self> {
        #[cfg(not(target_os = "macos"))]
        let cpu_model = fs::read_to_string("/proc/cpuinfo")
            .ok()
            .and_then(|t| {
                t.lines()
                    .find(|l| l.starts_with("model name"))
                    .and_then(|l| l.split_once(':'))
                    .map(|(_, v)| super::sanitize(v.trim()))
            })
            .unwrap_or_default();
        #[cfg(target_os = "macos")]
        let cpu_model = sysctl_str("machdep.cpu.brand_string")
            .map(|v| super::sanitize(&v))
            .unwrap_or_default();
        let mut p = Self {
            items: Vec::new(),
            rows: Vec::new(),
            prev: None,
            hist: HashMap::new(),
            cores: Vec::new(),
            cpu_model,
            io_view: false,
            wsl: false,
            host: None,
            host_fixture: None,
            drives: Vec::new(),
            gpu: None,
            gpu_fixture: None,
        };
        // Tests never start PowerShell or nvidia-smi: they give figures as fixtures.
        if !cfg!(test) {
            if crate::net::is_wsl() {
                p.wsl = true;
                p.host = Some(super::winhost::Sampler::start());
            }
            p.gpu = Some(GpuSampler::start());
        }
        p.refresh()?;
        Ok(p)
    }

    fn push(&mut self, key: &str, v: f64) {
        let h = self.hist.entry(key.to_string()).or_default();
        if h.len() == HISTORY {
            h.pop_front();
        }
        h.push_back(v);
    }

    /// (average, peak) of a series, for the facts beside the graph.
    fn stats(&self, key: &str) -> Option<(f64, f64)> {
        let h = self.hist.get(key).filter(|h| !h.is_empty())?;
        let avg = h.iter().sum::<f64>() / h.len() as f64;
        let peak = h.iter().cloned().fold(0.0, f64::max);
        Some((avg, peak))
    }

    fn span(&self, key: &str) -> String {
        let n = self.hist.get(key).map_or(0, |h| h.len());
        format!("over {} samples", n)
    }

    fn add(&mut self, key: String, name: String, frac: Option<f64>, value: String, row: Row) {
        let bar = frac.map_or_else(|| " ".repeat(METER), |f| meter(f, METER));
        self.items.push(Item {
            key,
            name,
            cols: vec![bar, value],
            kind: kind_for(frac),
        });
        self.rows.push(row);
    }

    /// A section header row: `░▒▓ CPU ▓▒░`, the headline's style. Not a resource.
    fn header(&mut self, title: &str) {
        // On WSL the Linux figures are the VM's: say so, so 30 G is not read as the PC's RAM.
        let shown = if self.wsl && matches!(title, "CPU" | "Memory" | "Storage" | "Network") {
            format!("{title} (WSL VM)")
        } else {
            title.to_string()
        };
        self.items.push(Item {
            key: format!("h:{title}"),
            name: format!("░▒▓ {shown} ▓▒░"),
            cols: vec![String::new(), String::new()],
            kind: ItemKind::Header,
        });
        self.rows.push(Row {
            details: vec![],
            status: String::new(),
            graph: None,
            bars: None,
            views: None,
        });
    }

    /// WSL: the Windows host's own CPU, memory and drives (C:, D:, …), from the sampler.
    fn host_section(&mut self) {
        let Some(h) = self
            .host
            .as_ref()
            .map(|s| s.get())
            .or_else(|| self.host_fixture.clone())
        else {
            return;
        };
        self.header("Windows host");
        if h.at.is_none() && h.mem.is_none() {
            let why = h.error.clone().unwrap_or_else(|| "asking Windows…".into());
            self.items.push(Item {
                key: "host:none".into(),
                name: "Windows".into(),
                cols: vec![String::new(), super::sanitize(&why)],
                kind: ItemKind::Dim,
            });
            self.rows.push(Row {
                status: format!("Windows host figures: {why}"),
                details: vec![("Windows host".into(), super::sanitize(&why))],
                graph: None,
                bars: None,
                views: None,
            });
            return;
        }
        let source = ("Measured by".to_string(), "Windows, every 3 s".to_string());

        // CPU: the whole PC, every Windows process and the WSL VM together.
        if let Some(c) = h.cpu {
            self.push("host:cpu", c);
        }
        let f = h.cpu.map(|c| (c / 100.0).clamp(0.0, 1.0));
        let mut d = vec![("Busy now".to_string(), h.cpu.map_or("…".into(), pct))];
        if let Some((avg, peak)) = self.stats("host:cpu") {
            d.push((
                "Average".into(),
                format!("{} {}", pct(avg), self.span("host:cpu")),
            ));
            d.push(("Peak".into(), pct(peak)));
        }
        d.push(source.clone());
        self.add(
            "host:cpu".into(),
            "CPU".into(),
            f,
            h.cpu.map_or("…".into(), pct),
            Row {
                status: format!(
                    "Whole PC (Windows and WSL): {}",
                    h.cpu.map_or("…".into(), pct)
                ),
                details: d,
                graph: Some(GraphSpec {
                    series: vec![("", "host:cpu".into())],
                    max: Max::Fixed(100.0),
                    fmt: pct,
                }),
                bars: None,
                views: None,
            },
        );

        // Memory: the PC's, not the VM's share of it.
        if let Some((total, free)) = h.mem {
            let used = total.saturating_sub(free);
            let f = used as f64 / total.max(1) as f64;
            self.push("host:mem", f * 100.0);
            let mut d = vec![
                ("Used".into(), bytes(used as f64)),
                ("Available".into(), bytes(free as f64)),
                ("Total".into(), bytes(total as f64)),
            ];
            if let Some((_, peak)) = self.stats("host:mem") {
                d.push(("Peak".into(), pct(peak)));
            }
            d.push(source.clone());
            self.add(
                "host:mem".into(),
                "Memory".into(),
                Some(f),
                format!("{} / {}", bytes(used as f64), bytes(total as f64)),
                Row {
                    status: format!(
                        "PC memory: {} used, {} available",
                        bytes(used as f64),
                        bytes(free as f64)
                    ),
                    details: d,
                    graph: Some(GraphSpec {
                        series: vec![("", "host:mem".into())],
                        max: Max::Fixed(100.0),
                        fmt: pct,
                    }),
                    bars: None,
                    views: None,
                },
            );
        }

        // Drives: space from WSL's own mount (instant), I/O and the disk model from Windows.
        for (letter, point) in self.drives.clone() {
            let Some((total, used, avail)) = statvfs(&point) else {
                continue;
            };
            if total == 0 {
                continue;
            }
            let key = format!("drive:{letter}");
            let f = used as f64 / (used + avail).max(1) as f64;
            self.push(&key, f * 100.0);
            let io = h.io.get(&letter).copied();
            let (ka, kb) = (format!("hostio:{letter}:a"), format!("hostio:{letter}:b"));
            if let Some((r, w)) = io {
                self.push(&ka, r);
                self.push(&kb, w);
            }
            let space = format!("{} / {}", bytes(used as f64), bytes(total as f64));
            let io_text = io.map_or("…".into(), |(r, w)| {
                format!("R {}  W {}", rate(r), rate(w))
            });
            let mut d = vec![("Drive".into(), letter.clone())];
            if let Some(m) = h.drives.get(&letter) {
                d.push(("Disk".into(), m.clone()));
            }
            d.extend([
                ("In WSL at".into(), super::sanitize(&point)),
                (
                    "Used".into(),
                    format!("{} ({})", bytes(used as f64), pct(f * 100.0)),
                ),
                ("Free".into(), bytes(avail as f64)),
                ("Size".into(), bytes(total as f64)),
                ("Read now".into(), io.map_or("…".into(), |r| rate(r.0))),
                ("Write now".into(), io.map_or("…".into(), |r| rate(r.1))),
            ]);
            if let (Some((aa, ap)), Some((ba, bp))) = (self.stats(&ka), self.stats(&kb)) {
                d.push((
                    "Read avg / peak".into(),
                    format!("{} / {}", rate(aa), rate(ap)),
                ));
                d.push((
                    "Write avg / peak".into(),
                    format!("{} / {}", rate(ba), rate(bp)),
                ));
            }
            let model = h
                .drives
                .get(&letter)
                .map_or(String::new(), |m| format!(" · {m}"));
            self.add(
                key,
                format!("Drive {letter}"),
                Some(f),
                space.clone(),
                Row {
                    status: format!("{letter} {} free{model} · {io_text}", bytes(avail as f64)),
                    details: d,
                    graph: Some(GraphSpec {
                        series: vec![("Read", ka), ("Write", kb)],
                        max: Max::Peak(1024.0),
                        fmt: rate,
                    }),
                    bars: None,
                    views: Some([vec![meter(f, METER), space], vec![String::new(), io_text]]),
                },
            );
        }
    }

    /// GPU utilization, VRAM/GTT, temperature, clock, and power (NVIDIA nvidia-smi and AMD amdgpu sysfs).
    fn gpu_section(&mut self) {
        let gpus = self
            .gpu_fixture
            .clone()
            .or_else(|| self.gpu.as_ref().map(GpuSampler::get))
            .unwrap_or_default();
        if gpus.is_empty() {
            return;
        }
        let multi = gpus.len() > 1;
        self.header("GPU");
        for (idx, g) in gpus.iter().enumerate() {
            let suffix = if multi {
                format!(" {idx}")
            } else {
                String::new()
            };
            let util_key = format!("gpu:{idx}:util");
            let vram_key = format!("gpu:{idx}:vram");
            let mem_lbl = if g.mem_label.is_empty() {
                "VRAM"
            } else {
                g.mem_label.as_str()
            };
            let src_lbl = if g.source.is_empty() {
                "nvidia-smi"
            } else {
                g.source.as_str()
            };
            self.push(&util_key, g.util_pct);
            let util_frac = (g.util_pct / 100.0).clamp(0.0, 1.0);
            let mut now_parts = vec![pct(g.util_pct)];
            if let Some(tc) = g.temp_c {
                now_parts.push(format!("{tc}°C"));
            }
            if let Some(pw) = g.power_w {
                now_parts.push(format!("{pw:.0}W"));
            }
            let now_str = now_parts.join(" · ");
            let mut d = vec![
                ("Model".into(), g.name.clone()),
                ("Busy now".into(), pct(g.util_pct)),
            ];
            if let Some((avg, peak)) = self.stats(&util_key) {
                d.push((
                    "Average".into(),
                    format!("{} {}", pct(avg), self.span(&util_key)),
                ));
                d.push(("Peak".into(), pct(peak)));
            }
            if let Some(tc) = g.temp_c {
                d.push(("Temperature".into(), format!("{tc} °C")));
            }
            if let Some(pw) = g.power_w {
                let lim = g
                    .power_limit_w
                    .map_or(String::new(), |l| format!(" / {l:.0} W"));
                d.push(("Power".into(), format!("{pw:.0} W{lim}")));
            }
            if let Some(mhz) = g.clock_mhz {
                d.push(("GPU Clock".into(), format!("{mhz} MHz")));
            }
            d.push(("Measured by".into(), format!("{src_lbl}, every 2 s")));
            self.add(
                util_key.clone(),
                format!("GPU{suffix}"),
                Some(util_frac),
                now_str.clone(),
                Row {
                    status: format!("{}: {now_str}", g.name),
                    details: d,
                    graph: Some(GraphSpec {
                        series: vec![("", util_key)],
                        max: Max::Fixed(100.0),
                        fmt: pct,
                    }),
                    bars: None,
                    views: None,
                },
            );

            if g.vram_total > 0 {
                let vram_frac = (g.vram_used as f64 / g.vram_total as f64).clamp(0.0, 1.0);
                self.push(&vram_key, vram_frac * 100.0);
                let free = g.vram_total.saturating_sub(g.vram_used);
                let mut vd = vec![
                    ("Model".into(), g.name.clone()),
                    (
                        "Used".into(),
                        format!("{} ({})", bytes(g.vram_used as f64), pct(vram_frac * 100.0)),
                    ),
                    ("Free".into(), bytes(free as f64)),
                    ("Total".into(), bytes(g.vram_total as f64)),
                ];
                if let Some((cu, ct)) = g.carveout_vram {
                    vd.push((
                        "VRAM carve-out".into(),
                        format!("{} / {}", bytes(cu as f64), bytes(ct as f64)),
                    ));
                }
                if let Some((_, peak)) = self.stats(&vram_key) {
                    vd.push(("Peak".into(), pct(peak)));
                }
                vd.push(("Measured by".into(), format!("{src_lbl}, every 2 s")));
                let vstr = format!(
                    "{} / {}",
                    bytes(g.vram_used as f64),
                    bytes(g.vram_total as f64)
                );
                self.add(
                    vram_key.clone(),
                    format!("{mem_lbl}{suffix}"),
                    Some(vram_frac),
                    vstr.clone(),
                    Row {
                        status: format!(
                            "{} {mem_lbl}: {} used, {} free",
                            g.name,
                            bytes(g.vram_used as f64),
                            bytes(free as f64)
                        ),
                        details: vd,
                        graph: Some(GraphSpec {
                            series: vec![("", vram_key)],
                            max: Max::Fixed(100.0),
                            fmt: pct,
                        }),
                        bars: None,
                        views: None,
                    },
                );
            }
        }
    }

    /// Read and write now, average and peak, for the facts beside a disk's graph.
    fn io_facts(&self, dev: &str, now: Option<(f64, f64)>) -> Vec<(String, String)> {
        let (ka, kb) = (format!("io:{dev}:a"), format!("io:{dev}:b"));
        let mut d = vec![
            ("I/O device".into(), super::sanitize(dev)),
            ("Read now".into(), now.map_or("…".into(), |r| rate(r.0))),
            ("Write now".into(), now.map_or("…".into(), |r| rate(r.1))),
        ];
        if let (Some((aa, ap)), Some((ba, bp))) = (self.stats(&ka), self.stats(&kb)) {
            d.push((
                "Read avg / peak".into(),
                format!("{} / {}", rate(aa), rate(ap)),
            ));
            d.push((
                "Write avg / peak".into(),
                format!("{} / {}", rate(ba), rate(bp)),
            ));
        }
        d
    }

    /// Storage rows show their Space or I/O columns, as F4 last chose.
    fn apply_view(&mut self) {
        let which = usize::from(self.io_view);
        for (item, row) in self.items.iter_mut().zip(&self.rows) {
            if let Some(v) = &row.views {
                item.cols = v[which].clone();
                if self.io_view {
                    item.kind = ItemKind::File; // a busy disk is not a fault
                }
            }
        }
    }

    #[cfg(not(target_os = "macos"))]
    fn sample() -> Result<Sample> {
        let stat = fs::read_to_string("/proc/stat")?;
        let diskstats = fs::read_to_string("/proc/diskstats").unwrap_or_default();
        let net = fs::read_to_string("/proc/net/dev").unwrap_or_default();
        Ok(Sample {
            at: Instant::now(),
            cpu: parse_stat(&stat),
            // Partitions and device-mapper too: a filesystem's I/O is its own device's.
            disks: parse_diskstats(&diskstats, |_| true)
                .into_iter()
                .map(|(n, r, w)| (n, (r, w)))
                .collect(),
            net: parse_net_dev(&net)
                .into_iter()
                .filter(|(n, r, t)| link_worth_showing(n, *r, *t))
                .map(|(n, r, t)| (n, (r, t)))
                .collect(),
        })
    }

    #[cfg(target_os = "macos")]
    fn sample() -> Result<Sample> {
        let cpu = read_macos_cpu_times();
        let disks = read_macos_disks();
        let net = crate::net::read_interfaces()
            .into_iter()
            .filter(|i| {
                i.name != "lo0"
                    && i.state == "up"
                    && (i.counters.rx_bytes > 0 || i.counters.tx_bytes > 0)
            })
            .map(|i| (i.name, (i.counters.rx_bytes, i.counters.tx_bytes)))
            .collect();
        Ok(Sample {
            at: Instant::now(),
            cpu,
            disks,
            net,
        })
    }

    fn build(&mut self, now: &Sample, mem: Mem, load: Option<[f64; 3]>, mounts: Vec<Mount>) {
        self.items.clear();
        self.rows.clear();
        let prev = self.prev.take();
        let dt = prev
            .as_ref()
            .map(|p| now.at.duration_since(p.at).as_secs_f64())
            .filter(|d| *d > 0.0);
        let ncores = now.cpu.len().saturating_sub(1).max(1);

        // CPU, total and per core.
        let cpu_at = |i: usize| -> Option<f64> {
            busy_between(*prev.as_ref()?.cpu.get(i)?, *now.cpu.get(i)?)
        };
        self.cores = (1..now.cpu.len()).map(cpu_at).collect();
        let total = cpu_at(0);
        if let Some(f) = total {
            self.push("cpu", f * 100.0);
        }
        for (i, c) in self.cores.clone().iter().enumerate() {
            if let Some(f) = c {
                self.push(&format!("cpu{i}"), f * 100.0);
            }
        }
        let cpu_row = |me: &Self, key: &str, what: String, f: Option<f64>| {
            let mut d = vec![("Busy now".into(), f.map_or("…".into(), |f| pct(f * 100.0)))];
            if let Some((avg, peak)) = me.stats(key) {
                d.push(("Average".into(), format!("{} {}", pct(avg), me.span(key))));
                d.push(("Peak".into(), pct(peak)));
            }
            Row {
                status: format!(
                    "{what}: {}",
                    f.map_or("measuring…".into(), |f| pct(f * 100.0))
                ),
                details: d,
                graph: Some(GraphSpec {
                    series: vec![("", key.to_string())],
                    max: Max::Fixed(100.0),
                    fmt: pct,
                }),
                bars: None,
                views: None,
            }
        };
        self.host_section();
        self.gpu_section();
        self.header("CPU");
        let mut row = cpu_row(self, "cpu", "CPU".into(), total);
        row.details.insert(0, ("Cores".into(), ncores.to_string()));
        if !self.cpu_model.is_empty() {
            row.details
                .insert(0, ("Model".into(), self.cpu_model.clone()));
        }
        row.bars = Some(0..ncores);
        self.add(
            "cpu".into(),
            "CPU".into(),
            total,
            total.map_or("…".into(), |f| pct(f * 100.0)),
            row,
        );

        // Load: compared with the number of cores, since 4.0 is idle on 32 cores and a queue on 2.
        if let Some([l1, l5, l15]) = load {
            self.push("load", l1);
            let mut d = vec![
                ("1 min".into(), format!("{l1:.2}")),
                ("5 min".into(), format!("{l5:.2}")),
                ("15 min".into(), format!("{l15:.2}")),
                ("Cores".into(), ncores.to_string()),
            ];
            if let Some((_, peak)) = self.stats("load") {
                d.push(("Peak (1 min)".into(), format!("{peak:.2}")));
            }
            let frac = l1 / ncores as f64;
            self.add(
                "load".into(),
                "Load".into(),
                Some(frac),
                format!("{l1:.2} {l5:.2} {l15:.2}"),
                Row {
                    status: format!("Load {l1:.2}, {:.0}% of {ncores} cores", frac * 100.0),
                    details: d,
                    graph: Some(GraphSpec {
                        series: vec![("", "load".into())],
                        max: Max::Peak(ncores as f64),
                        fmt: load_fmt,
                    }),
                    bars: None,
                    views: None,
                },
            );
        }

        // Cores as a grid, four to a row: 32 single rows would push everything else away.
        if !self.cores.is_empty() {
            self.header("Cores");
        }
        let n = self.cores.len();
        for first in (0..n).step_by(CORES_PER_ROW) {
            let range = first..(first + CORES_PER_ROW).min(n);
            let key = format!("cores:{}-{}", range.start, range.end - 1);
            let fs: Vec<Option<f64>> = self.cores[range.clone()].to_vec();
            let known: Vec<f64> = fs.iter().flatten().copied().collect();
            let avg = (!known.is_empty()).then(|| known.iter().sum::<f64>() / known.len() as f64);
            if let Some(a) = avg {
                self.push(&key, a * 100.0);
            }
            let name = range
                .clone()
                .zip(&fs)
                .map(|(i, f)| format!("{i:>2} {}", meter(f.unwrap_or(0.0), 3)))
                .collect::<Vec<_>>()
                .join(" ");
            let what = format!("Cores {}–{}", range.start, range.end - 1);
            let mut row = cpu_row(self, &key, what.clone(), avg);
            row.details[0].0 = "Average now".into();
            row.bars = Some(range);
            self.add(
                key,
                name,
                avg,
                avg.map_or("…".into(), |f| format!("avg {}", pct(f * 100.0))),
                row,
            );
        }

        // Memory and swap.
        self.header("Memory");
        if mem.total > 0 {
            let used = mem.total.saturating_sub(mem.available);
            let f = used as f64 / mem.total as f64;
            self.push("mem", f * 100.0);
            let mut d = vec![
                ("Used".into(), bytes(used as f64)),
                ("Available".into(), bytes(mem.available as f64)),
                ("Total".into(), bytes(mem.total as f64)),
            ];
            if let Some((_, peak)) = self.stats("mem") {
                d.push(("Peak".into(), pct(peak)));
            }
            self.add(
                "mem".into(),
                "Memory".into(),
                Some(f),
                format!("{} / {}", bytes(used as f64), bytes(mem.total as f64)),
                Row {
                    status: format!(
                        "Memory: {} used, {} available",
                        bytes(used as f64),
                        bytes(mem.available as f64)
                    ),
                    details: d,
                    graph: Some(GraphSpec {
                        series: vec![("", "mem".into())],
                        max: Max::Fixed(100.0),
                        fmt: pct,
                    }),
                    bars: None,
                    views: None,
                },
            );
        }
        {
            let used = mem.swap_total.saturating_sub(mem.swap_free);
            let f = (mem.swap_total > 0).then(|| used as f64 / mem.swap_total as f64);
            self.push("swap", f.unwrap_or(0.0) * 100.0);
            let value = if mem.swap_total == 0 {
                "none".to_string()
            } else {
                format!("{} / {}", bytes(used as f64), bytes(mem.swap_total as f64))
            };
            self.add(
                "swap".into(),
                "Swap".into(),
                f,
                value.clone(),
                Row {
                    status: format!("Swap: {value}"),
                    details: vec![
                        ("Used".into(), bytes(used as f64)),
                        ("Total".into(), bytes(mem.swap_total as f64)),
                    ],
                    graph: Some(GraphSpec {
                        series: vec![("", "swap".into())],
                        max: Max::Fixed(100.0),
                        fmt: pct,
                    }),
                    bars: None,
                    views: None,
                },
            );
        }

        // Storage: one row per mounted filesystem, carrying the I/O of the device under it.
        // F4 shows its space or its I/O. Disks nothing is mounted from follow as I/O rows.
        self.header("Storage");
        let mut io: HashMap<String, (f64, f64)> = HashMap::new();
        for (name, &(r, w)) in &now.disks {
            let old = prev.as_ref().and_then(|p| p.disks.get(name));
            if let (Some(&(pr, pw)), Some(dt)) = (old, dt) {
                let (ra, wa) = (
                    r.saturating_sub(pr) as f64 / dt,
                    w.saturating_sub(pw) as f64 / dt,
                );
                self.push(&format!("io:{name}:a"), ra);
                self.push(&format!("io:{name}:b"), wa);
                io.insert(name.clone(), (ra, wa));
            }
        }
        let sys = Path::new("/sys/class/block");
        let mut covered: HashSet<String> = HashSet::new();
        for m in mounts {
            let Some((total, used, avail)) = statvfs(&m.point) else {
                continue;
            };
            if total == 0 {
                continue;
            }
            let key = format!("fs:{}", m.point);
            let f = used as f64 / (used + avail).max(1) as f64;
            self.push(&key, f * 100.0);
            let point = super::sanitize(&m.point);
            let dev = match_mount_disk(&m.device, &m.point, &now.disks);
            if let Some(d) = &dev {
                covered.insert(d.clone());
                covered.extend(whole_disks(d, sys));
            }
            let space = format!("{} / {}", bytes(used as f64), bytes(total as f64));
            let io_text = match &dev {
                None => "no I/O figures".to_string(),
                Some(d) => io.get(d).map_or("…".into(), |&(r, w)| {
                    format!("R {}  W {}", rate(r), rate(w))
                }),
            };
            let mut details = vec![
                ("Mounted on".into(), point.clone()),
                ("Device".into(), super::sanitize(&m.device)),
                ("Type".into(), super::sanitize(&m.fstype)),
                (
                    "Used".into(),
                    format!("{} ({})", bytes(used as f64), pct(f * 100.0)),
                ),
                ("Free".into(), bytes(avail as f64)),
                ("Size".into(), bytes(total as f64)),
            ];
            if let Some(d) = &dev {
                details.extend(self.io_facts(d, io.get(d).copied()));
            }
            // The graph is the I/O when there is any to draw: space barely moves.
            let graph = match &dev {
                Some(d) => GraphSpec {
                    series: vec![
                        ("Read", format!("io:{d}:a")),
                        ("Write", format!("io:{d}:b")),
                    ],
                    max: Max::Peak(1024.0),
                    fmt: rate,
                },
                None => GraphSpec {
                    series: vec![("", key.clone())],
                    max: Max::Fixed(100.0),
                    fmt: pct,
                },
            };
            self.add(
                key,
                format!("Disk {point}"),
                Some(f),
                space.clone(),
                Row {
                    status: format!("{point}: {} free · {io_text}", bytes(avail as f64)),
                    details,
                    graph: Some(graph),
                    bars: None,
                    views: Some([vec![meter(f, METER), space], vec![String::new(), io_text]]),
                },
            );
        }
        // Whole disks nothing here is mounted from (raw, RAID or ZFS members, WSL's own).
        let mut loose: Vec<String> = now
            .disks
            .iter()
            .filter(|(n, (r, w))| {
                (*r > 0 || *w > 0)
                    && !covered.contains(*n)
                    && (cfg!(target_os = "macos") || Path::new("/sys/block").join(n).exists())
            })
            .map(|(n, _)| n.clone())
            .collect();
        loose.sort();
        for name in loose {
            let shown = super::sanitize(&name);
            let value = io.get(&name).map_or("…".into(), |&(r, w)| {
                format!("R {}  W {}", rate(r), rate(w))
            });
            let details = self.io_facts(&name, io.get(&name).copied());
            self.items.push(Item {
                key: format!("io:{name}"),
                name: format!("I/O {shown}"),
                cols: vec![String::new(), value.clone()],
                kind: ItemKind::File,
            });
            self.rows.push(Row {
                status: format!("{shown} (nothing mounted from it here): {value}"),
                details,
                graph: Some(GraphSpec {
                    series: vec![
                        ("Read", format!("io:{name}:a")),
                        ("Write", format!("io:{name}:b")),
                    ],
                    max: Max::Peak(1024.0),
                    fmt: rate,
                }),
                bars: None,
                views: None,
            });
        }
        self.apply_view();

        // Disk I/O and network: two rates each.
        let pairs = |me: &mut Self,
                     kind: &str,
                     label: &str,
                     names: (&'static str, &'static str),
                     arrows: (&str, &str),
                     cur: &HashMap<String, (u64, u64)>,
                     old: Option<&HashMap<String, (u64, u64)>>| {
            let mut keys: Vec<&String> = cur.keys().collect();
            keys.sort();
            for name in keys {
                let (a, b) = cur[name];
                let rates = old.and_then(|o| o.get(name)).zip(dt).map(|((pa, pb), dt)| {
                    (
                        a.saturating_sub(*pa) as f64 / dt,
                        b.saturating_sub(*pb) as f64 / dt,
                    )
                });
                let key = format!("{kind}:{name}");
                let (ka, kb) = (format!("{key}:a"), format!("{key}:b"));
                if let Some((ra, rb)) = rates {
                    me.push(&ka, ra);
                    me.push(&kb, rb);
                }
                let shown = super::sanitize(name);
                let value = rates.map_or("…".into(), |(ra, rb)| {
                    format!("{}{} {}{}", arrows.0, rate(ra), arrows.1, rate(rb))
                });
                let mut d = vec![
                    (
                        format!("{} now", names.0),
                        rates.map_or("…".into(), |r| rate(r.0)),
                    ),
                    (
                        format!("{} now", names.1),
                        rates.map_or("…".into(), |r| rate(r.1)),
                    ),
                ];
                if let (Some((aa, ap)), Some((ba, bp))) = (me.stats(&ka), me.stats(&kb)) {
                    d.push((
                        format!("{} avg / peak", names.0),
                        format!("{} / {}", rate(aa), rate(ap)),
                    ));
                    d.push((
                        format!("{} avg / peak", names.1),
                        format!("{} / {}", rate(ba), rate(bp)),
                    ));
                }
                d.push((format!("{} since boot", names.0), bytes(a as f64)));
                d.push((format!("{} since boot", names.1), bytes(b as f64)));
                me.items.push(Item {
                    key,
                    name: format!("{label} {shown}"),
                    // No meter: a rate has no 100 %, and a bar against its own peak would
                    // turn red on an ordinary busy minute.
                    cols: vec![String::new(), value.clone()],
                    // A busy disk or link is not a fault: no warn colours on rates.
                    kind: ItemKind::File,
                });
                me.rows.push(Row {
                    status: format!("{label} {shown}: {value}"),
                    details: d,
                    graph: Some(GraphSpec {
                        series: vec![(names.0, ka), (names.1, kb)],
                        max: Max::Peak(1024.0),
                        fmt: rate,
                    }),
                    bars: None,
                    views: None,
                });
            }
        };
        self.header("Network");
        pairs(
            self,
            "net",
            "Net",
            ("Received", "Sent"),
            ("↓", " ↑"),
            &now.net,
            prev.as_ref().map(|p| &p.net),
        );

        // Prune history keys for vanished interfaces/drives so long sessions stay bounded.
        let active_keys: std::collections::HashSet<&str> =
            self.items.iter().map(|i| i.key.as_str()).collect();
        self.hist.retain(|k, _| {
            active_keys.contains(k.as_str())
                || k.strip_suffix(".r")
                    .is_some_and(|b| active_keys.contains(b))
                || k.strip_suffix(".w")
                    .is_some_and(|b| active_keys.contains(b))
        });

        self.prev = Some(Sample {
            at: now.at,
            cpu: now.cpu.clone(),
            disks: now.disks.clone(),
            net: now.net.clone(),
        });
    }
}

impl Provider for PerfProvider {
    fn source(&self) -> Source {
        Source::Performance
    }

    fn title(&self) -> String {
        let gpu_tag = self
            .items
            .iter()
            .find(|i| i.key == "gpu:0:util")
            .and_then(|i| i.cols[1].split('·').next())
            .map(|u| format!(" · GPU {}", u.trim()))
            .unwrap_or_default();
        let host_cpu = self.items.iter().find(|i| i.key == "host:cpu");
        if let (Some(h), Some(vm)) = (host_cpu, self.items.iter().find(|i| i.key == "cpu")) {
            return format!(
                "Performance: Windows CPU {} · WSL {}{gpu_tag}",
                h.cols[1].trim(),
                vm.cols[1].trim()
            );
        }
        match self.items.iter().find(|i| i.key == "cpu") {
            Some(cpu) => format!("Performance: CPU {}{gpu_tag}", cpu.cols[1].trim()),
            None => "Performance".into(),
        }
    }

    fn columns(&self) -> Vec<Column> {
        vec![
            Column::new("Resource", Constraint::Fill(1)),
            Column::new("Use", Constraint::Length(METER as u16)).gauge(),
            Column::new("Now", Constraint::Length(21)).right(),
        ]
    }

    fn items(&self) -> &[Item] {
        &self.items
    }

    fn refresh(&mut self) -> Result<()> {
        // A refresh right after the last sample (Ctrl+R, an F4 toggle) would measure rates
        // over a few milliseconds: noise. Keep the last sample and just redraw.
        if self
            .prev
            .as_ref()
            .is_some_and(|p| p.at.elapsed() < Duration::from_millis(500))
        {
            self.apply_view();
            return Ok(());
        }
        let now = Self::sample()?;
        #[cfg(not(target_os = "macos"))]
        let (mem, load, mounts) = {
            let mem = parse_meminfo(&fs::read_to_string("/proc/meminfo").unwrap_or_default());
            let load = fs::read_to_string("/proc/loadavg")
                .ok()
                .and_then(|t| parse_loadavg(&t));
            let mounts_text = fs::read_to_string("/proc/mounts").unwrap_or_default();
            if self.wsl || self.host_fixture.is_some() {
                self.drives = super::winhost::drvfs_drives(&mounts_text);
            }
            (mem, load, parse_mounts(&mounts_text))
        };
        #[cfg(target_os = "macos")]
        let (mem, load, mounts) = (
            read_macos_mem(),
            read_macos_loadavg(),
            read_macos_local_mounts(),
        );
        self.build(&now, mem, load, mounts);
        Ok(())
    }

    fn status(&self, idx: usize) -> String {
        self.rows
            .get(idx)
            .map_or_else(String::new, |r| r.status.clone())
    }

    fn activate(&mut self, _idx: usize) -> Result<Nav> {
        Ok(Nav::Stay)
    }

    /// F4 names the view it switches to.
    fn action(&self, key: u8, _idx: usize) -> Option<ActionDef> {
        (key == 4).then(|| ActionDef::new(if self.io_view { "Space" } else { "I/O" }))
    }

    fn perform(&mut self, key: u8, _idx: usize, _ctx: &ActionCtx) -> Result<Outcome> {
        if key != 4 {
            bail!("F{key} does nothing here");
        }
        self.io_view = !self.io_view;
        self.apply_view();
        Ok(Outcome::Done(if self.io_view {
            "Storage shows read/write (F4 for space)".into()
        } else {
            "Storage shows space (F4 for read/write)".into()
        }))
    }

    fn details(&self, idx: usize) -> Vec<(String, String)> {
        self.rows
            .get(idx)
            .map_or_else(Vec::new, |r| r.details.clone())
    }

    fn graph(&self, idx: usize) -> Option<Graph> {
        let row = self.rows.get(idx)?;
        let spec = row.graph.as_ref()?;
        let series: Vec<(String, Vec<f64>)> = spec
            .series
            .iter()
            .map(|(name, key)| {
                let v = self
                    .hist
                    .get(key)
                    .map(|h| h.iter().copied().collect())
                    .unwrap_or_default();
                (name.to_string(), v)
            })
            .collect();
        let max = match spec.max {
            Max::Fixed(m) => m,
            Max::Peak(floor) => {
                let peak = series
                    .iter()
                    .flat_map(|(_, v)| v.iter().copied())
                    .fold(0.0, f64::max);
                (peak * 1.1).max(floor)
            }
        };
        let bars = match &row.bars {
            Some(r) => r
                .clone()
                .filter_map(|i| Some((format!("{i:>2}"), self.cores.get(i)?.unwrap_or(0.0))))
                .collect(),
            None => Vec::new(),
        };
        Some(Graph {
            series,
            max,
            fmt: spec.fmt,
            bars,
        })
    }

    fn refresh_every(&self) -> Option<Duration> {
        Some(Duration::from_secs(1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// On WSL: a Windows host section with the PC's own figures, and the Linux sections
    /// labelled as the VM's. Host figures are a fixture here: tests never start PowerShell.
    #[test]
    fn wsl_shows_the_windows_host_and_labels_the_vm() {
        let mut p = PerfProvider::new().unwrap();
        let mut h = super::super::winhost::Host::default();
        super::super::winhost::parse(
            "MEM|66208008|49169608\nCPU|22\nIO|C:|1048576|0\nDRIVE|C|WD_BLACK SN770 2TB|NVMe\n",
            &mut h,
        );
        h.at = Some(Instant::now());
        p.wsl = true;
        p.host_fixture = Some(h);
        std::thread::sleep(Duration::from_millis(600));
        p.refresh().unwrap();
        let at = |k: &str| p.items.iter().position(|i| i.key == k);
        let host = at("h:Windows host").expect("a Windows host section");
        assert!(host < at("h:CPU").unwrap(), "the PC first, then the VM");
        let mem = &p.items[at("host:mem").unwrap()];
        assert!(
            mem.cols[1].ends_with("/ 63.1 G"),
            "the PC's 64 GB: {:?}",
            mem.cols
        );
        assert_eq!(p.items[at("host:cpu").unwrap()].cols[1], "22%");
        assert!(p.items[at("h:Memory").unwrap()].name.contains("(WSL VM)"));
        assert!(
            p.title().starts_with("Performance: Windows CPU 22%"),
            "{}",
            p.title()
        );
        // Drive rows exist only where WSL mounted Windows drives (not on CI).
        if let Some(c) = at("drive:C:") {
            let d = &p.rows[c].details;
            assert!(
                d.iter().any(|(k, v)| k == "Disk" && v.contains("WD_BLACK")),
                "{d:?}"
            );
        }
    }

    #[test]
    fn without_figures_yet_it_says_so() {
        let mut p = PerfProvider::new().unwrap();
        p.wsl = true;
        p.host_fixture = Some(super::super::winhost::Host {
            error: Some("PowerShell not found".into()),
            ..Default::default()
        });
        std::thread::sleep(Duration::from_millis(600));
        p.refresh().unwrap();
        let row = p
            .items
            .iter()
            .find(|i| i.key == "host:none")
            .expect("a row that says why");
        assert!(row.cols[1].contains("PowerShell not found"));
    }

    /// A sysfs tree as a server has it: sda with partition sda1, and an LVM volume dm-0
    /// built on sdb2.
    fn fake_sysfs() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        let dev = d.path().join("devices");
        let class = d.path().join("class");
        fs::create_dir_all(dev.join("sda/sda1")).unwrap();
        fs::write(dev.join("sda/sda1/partition"), "1").unwrap();
        fs::create_dir_all(dev.join("sdb/sdb2")).unwrap();
        fs::write(dev.join("sdb/sdb2/partition"), "2").unwrap();
        fs::create_dir_all(dev.join("dm-0/slaves/sdb2")).unwrap();
        fs::create_dir_all(&class).unwrap();
        for (n, at) in [
            ("sda", "sda"),
            ("sda1", "sda/sda1"),
            ("sdb", "sdb"),
            ("sdb2", "sdb/sdb2"),
            ("dm-0", "dm-0"),
        ] {
            std::os::unix::fs::symlink(dev.join(at), class.join(n)).unwrap();
        }
        d
    }

    #[test]
    fn a_mount_finds_the_disks_under_it() {
        let d = fake_sysfs();
        let class = d.path().join("class");
        assert_eq!(whole_disks("sda1", &class), ["sda"], "a partition's disk");
        assert_eq!(
            whole_disks("dm-0", &class),
            ["sdb"],
            "LVM: through its slaves"
        );
        assert_eq!(
            whole_disks("sda", &class),
            ["sda"],
            "a whole disk is itself"
        );
    }

    #[test]
    fn a_mapper_name_resolves_to_its_dm_device() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("dm-0"), "").unwrap();
        fs::create_dir(d.path().join("mapper")).unwrap();
        std::os::unix::fs::symlink("../dm-0", d.path().join("mapper/vg-root")).unwrap();
        let link = d.path().join("mapper/vg-root");
        assert_eq!(
            device_name(&link.display().to_string()).as_deref(),
            Some("dm-0")
        );
    }

    #[test]
    fn f4_switches_storage_between_space_and_io() {
        let mut p = PerfProvider::new().unwrap();
        std::thread::sleep(Duration::from_millis(600));
        p.refresh().unwrap();
        let root = p
            .items
            .iter()
            .position(|i| i.key == "fs:/")
            .expect("/ is listed");
        assert!(
            p.items[root].cols[1].contains(" / "),
            "space first: {:?}",
            p.items[root]
        );
        assert_eq!(p.action(4, root).unwrap().label, "I/O");
        p.perform(
            4,
            root,
            &ActionCtx {
                target_dir: None,
                input: None,
                dest: None,
                overwrite: false,
            },
        )
        .unwrap();
        p.refresh().unwrap(); // the app refreshes after an action: must not undo the switch
        let v = &p.items[root].cols[1];
        assert!(
            v.starts_with("R ") || v == "…" || v.starts_with("no I/O"),
            "{v}"
        );
        assert!(
            p.items[root].cols[0].is_empty(),
            "no space meter in the I/O view"
        );
        assert_eq!(p.action(4, root).unwrap().label, "Space");
        // A disk with a mounted filesystem is not listed again as a bare I/O row.
        if let Some(dev) = p.rows[root].details.iter().find(|(k, _)| k == "I/O device") {
            let dup = format!("io:{}", dev.1);
            assert!(!p.items.iter().any(|i| i.key == dup), "{dup} listed twice");
        }
    }

    #[test]
    fn cpu_busy_is_the_change_in_non_idle_time() {
        let a = parse_stat("cpu  100 0 100 700 100 0 0 0 0 0\ncpu0 50 0 50 350 50 0 0 0 0 0\n");
        let b = parse_stat("cpu  200 0 150 800 150 0 0 0 0 0\ncpu0 50 0 50 450 50 0 0 0 0 0\n");
        assert_eq!(a.len(), 2);
        // total moved 300, of which idle+iowait 150: half busy.
        assert_eq!(busy_between(a[0], b[0]), Some(0.5));
        // core 0 only idled.
        assert_eq!(busy_between(a[1], b[1]), Some(0.0));
        // No time passed: no reading, not 0 % or a division by zero.
        assert_eq!(busy_between(a[0], a[0]), None);
    }

    #[test]
    fn memory_used_excludes_reclaimable_cache() {
        let m = parse_meminfo(
            "MemTotal:       16000 kB\nMemFree:         1000 kB\nMemAvailable:   12000 kB\nCached: 9000 kB\nSwapTotal: 2048 kB\nSwapFree: 1024 kB\n",
        );
        assert_eq!(m.total, 16000 * 1024);
        assert_eq!(m.available, 12000 * 1024);
        assert_eq!(m.swap_total - m.swap_free, 1024 * 1024);
    }

    #[test]
    fn net_skips_loopback_and_reads_rx_tx() {
        let t = "Inter-|   Receive |  Transmit\n face |bytes packets ...\n    lo:  5 1 0 0 0 0 0 0  5 1 0 0 0 0 0 0\n  eth0: 1000 10 0 0 0 0 0 0 2000 20 0 0 0 0 0 0\n";
        assert_eq!(parse_net_dev(t), vec![("eth0".to_string(), 1000, 2000)]);
    }

    #[test]
    fn diskstats_keeps_whole_used_disks_only() {
        let t = "   7  0 loop0 9 0 9 0 9 0 9 0 0 0 0\n   8  0 sda 1 0 10 0 1 0 20 0 0 0 0\n   8  1 sda1 1 0 10 0 1 0 20 0 0 0 0\n   8 16 sdb 0 0 0 0 0 0 0 0 0 0 0\n";
        let disks = parse_diskstats(t, |n| n == "sda" || n == "sdb" || n == "loop0");
        assert_eq!(disks, vec![("sda".to_string(), 10 * 512, 20 * 512)]);
    }

    #[test]
    fn mounts_are_real_devices_once_each() {
        let t = "/dev/sdd / ext4 rw 0 0\nproc /proc proc rw 0 0\n/dev/sdd /var/lib/docker ext4 rw 0 0\n/dev/loop3 /snap/x/1 squashfs ro 0 0\n/dev/sde /media/my\\040disk vfat rw 0 0\n";
        let m = parse_mounts(t);
        let points: Vec<&str> = m.iter().map(|m| m.point.as_str()).collect();
        assert_eq!(points, vec!["/", "/media/my disk"]);
    }

    #[test]
    fn meter_has_eighth_resolution_and_fixed_width() {
        assert_eq!(meter(0.0, 4), "    ");
        assert_eq!(meter(1.0, 4), "████");
        assert_eq!(meter(0.5, 4), "██  ");
        assert_eq!(meter(1.0 / 32.0, 4), "▏   ");
        assert_eq!(meter(2.0, 4).chars().count(), 4, "clamped");
    }

    #[test]
    fn bytes_reads_like_a_person_would_say_it() {
        assert_eq!(bytes(512.0), "512 B");
        assert_eq!(bytes(1536.0), "1.5 K");
        assert_eq!(bytes(150.0 * 1024.0 * 1024.0 * 1024.0), "150 G");
    }

    /// On the real machine: the first sample cannot know rates, the second can.
    #[test]
    fn rates_need_two_samples() {
        let mut p = PerfProvider::new().unwrap();
        let cpu = p.items.iter().position(|i| i.key == "cpu").unwrap();
        assert_eq!(p.items[cpu].cols[1], "…", "one sample has no CPU rate");
        assert!(p.items.iter().any(|i| i.key == "mem"));
        // Past the 0.5 s guard: a quicker refresh keeps the last sample (no noisy rates).
        std::thread::sleep(Duration::from_millis(600));
        p.refresh().unwrap();
        assert!(p.items[cpu].cols[1].ends_with('%'), "{:?}", p.items[cpu]);
        let g = p.graph(cpu).unwrap();
        assert_eq!(g.series[0].1.len(), 1);
        assert!(!g.bars.is_empty(), "the CPU row carries per-core meters");
        // Cores sit in groups of four under their own header, right after CPU.
        let keys: Vec<&str> = p.items.iter().map(|i| i.key.as_str()).collect();
        let at = keys.iter().position(|k| *k == "h:Cores").unwrap();
        assert!(keys[at + 1].starts_with("cores:0-"), "{keys:?}");
        assert!(at < keys.iter().position(|k| *k == "h:Memory").unwrap());
        let group = p.graph(at + 1).unwrap();
        assert!(group.bars.len() <= 4 && !group.bars.is_empty());
        assert!(p.graph(at).is_none(), "a header has no graph");
        // Rates carry no meter: there is no 100 % to measure them against.
        if let Some(net) = p.items.iter().find(|i| i.key.starts_with("net:")) {
            assert!(net.cols[0].is_empty());
        }
    }

    #[test]
    fn nvidia_smi_lines_become_gpu_and_vram_rows_with_graphs() {
        let csv = "NVIDIA GeForce RTX 4090, 42, 19375, 24564, 58, 215.4, 450.0\n";
        let gpus = parse_nvidia_smi(csv);
        assert_eq!(gpus.len(), 1);
        assert_eq!(gpus[0].name, "NVIDIA GeForce RTX 4090");
        assert_eq!(gpus[0].util_pct, 42.0);
        assert_eq!(gpus[0].temp_c, Some(58));

        let mut p = PerfProvider::new().unwrap();
        p.gpu_fixture = Some(gpus);
        p.prev = None;
        p.refresh().unwrap();

        let gpu_idx = p
            .items
            .iter()
            .position(|i| i.key == "gpu:0:util")
            .expect("GPU row");
        let vram_idx = p
            .items
            .iter()
            .position(|i| i.key == "gpu:0:vram")
            .expect("VRAM row");
        assert!(
            p.items[gpu_idx].cols[1].contains("42%"),
            "{:?}",
            p.items[gpu_idx]
        );
        assert!(
            p.items[gpu_idx].cols[1].contains("58°C"),
            "{:?}",
            p.items[gpu_idx]
        );
        assert!(
            p.items[vram_idx].cols[1].contains("18.9 G / 24.0 G"),
            "{:?}",
            p.items[vram_idx]
        );
        assert!(p.title().contains("GPU 42%"), "{}", p.title());
        assert!(p.graph(gpu_idx).is_some(), "GPU util has a live graph");
        assert!(p.graph(vram_idx).is_some(), "VRAM has a live graph");
    }

    #[test]
    fn amdgpu_apu_sysfs_reports_gtt_and_carveout_with_graphs() {
        let root = tempfile::tempdir().unwrap();
        let dev = root.path().join("card1/device");
        let hwmon = dev.join("hwmon/hwmon4");
        fs::create_dir_all(&hwmon).unwrap();
        fs::write(dev.join("vendor"), "0x1002\n").unwrap();
        fs::write(dev.join("gpu_busy_percent"), "68\n").unwrap();
        fs::write(dev.join("mem_info_vram_used"), "287973376\n").unwrap();
        fs::write(dev.join("mem_info_vram_total"), "536870912\n").unwrap();
        fs::write(dev.join("mem_info_gtt_used"), "16106127360\n").unwrap(); // 15 GiB
        fs::write(dev.join("mem_info_gtt_total"), "51539607552\n").unwrap(); // 48 GiB
        fs::write(hwmon.join("name"), "amdgpu\n").unwrap();
        fs::write(hwmon.join("temp1_input"), "54000\n").unwrap();
        fs::write(hwmon.join("power1_average"), "42500000\n").unwrap();
        fs::write(hwmon.join("freq1_input"), "1100000000\n").unwrap();

        let gpus = read_amdgpu_sysfs(root.path(), "AMD RYZEN AI MAX+ 395 w/ Radeon 8060S");
        assert_eq!(gpus.len(), 1);
        assert_eq!(gpus[0].name, "AMD Radeon 8060S");
        assert_eq!(gpus[0].mem_label, "GTT");
        assert_eq!(gpus[0].util_pct, 68.0);
        assert_eq!(gpus[0].temp_c, Some(54));
        assert_eq!(gpus[0].clock_mhz, Some(1100));
        assert_eq!(gpus[0].carveout_vram, Some((287_973_376, 536_870_912)));

        let mut p = PerfProvider::new().unwrap();
        p.gpu_fixture = Some(gpus);
        p.prev = None;
        p.refresh().unwrap();

        let gpu_idx = p.items.iter().position(|i| i.key == "gpu:0:util").unwrap();
        let mem_idx = p.items.iter().position(|i| i.key == "gpu:0:vram").unwrap();
        assert_eq!(p.items[mem_idx].name, "GTT");
        assert!(p.items[mem_idx].cols[1].contains("15.0 G / 48.0 G"), "{:?}", p.items[mem_idx]);
        assert!(p.rows[gpu_idx].details.iter().any(|(k, v)| k == "GPU Clock" && v == "1100 MHz"));
        assert!(p.rows[mem_idx].details.iter().any(|(k, _)| k == "VRAM carve-out"));
        assert!(p.title().contains("GPU 68%"), "{}", p.title());
    }

    #[test]
    fn amdgpu_discrete_sysfs_reports_vram() {
        let root = tempfile::tempdir().unwrap();
        let dev = root.path().join("card0/device");
        fs::create_dir_all(&dev).unwrap();
        fs::write(dev.join("vendor"), "0x1002\n").unwrap();
        fs::write(dev.join("product_name"), "AMD Radeon RX 7900 XTX\n").unwrap();
        fs::write(dev.join("gpu_busy_percent"), "25\n").unwrap();
        fs::write(dev.join("mem_info_vram_used"), "8589934592\n").unwrap(); // 8 GiB
        fs::write(dev.join("mem_info_vram_total"), "25769803776\n").unwrap(); // 24 GiB
        fs::write(dev.join("mem_info_gtt_used"), "536870912\n").unwrap();
        fs::write(dev.join("mem_info_gtt_total"), "34359738368\n").unwrap(); // 32 GiB (< 2x VRAM)

        let gpus = read_amdgpu_sysfs(root.path(), "AMD Ryzen 9 7950X");
        assert_eq!(gpus.len(), 1);
        assert_eq!(gpus[0].name, "AMD Radeon RX 7900 XTX");
        assert_eq!(gpus[0].mem_label, "VRAM");
        assert_eq!(gpus[0].carveout_vram, None);
    }

    #[test]
    fn parses_macos_vm_stat_and_swapusage() {
        let vm = "\
Mach Virtual Memory Statistics: (page size of 16384 bytes)
Pages free:                               100000.
Pages active:                             200000.
Pages inactive:                           150000.
Pages wired down:                          50000.
Pages occupied by compressor:              50000.
";
        let total = 16u64 * 1024 * 1024 * 1024;
        let m = parse_macos_vm_stat(vm, total);
        assert_eq!(m.total, total);
        // (200000 + 50000 + 50000) * 16384 = 4_915_200_000 bytes used
        assert_eq!(m.total - m.available, 300_000 * 16384);

        let swap = "total = 2048.00M  used = 512.00M  free = 1536.00M  (encrypted)";
        let (st, sf) = parse_macos_swapusage(swap);
        assert_eq!(st, 2048 * 1024 * 1024);
        assert_eq!(sf, 1536 * 1024 * 1024);
    }

    #[test]
    fn parses_mclk_and_estimates_peak_bandwidth() {
        assert_eq!(
            parse_pp_dpm_mclk("0: 400Mhz \n1: 800Mhz \n2: 1000Mhz *\n"),
            Some(1000)
        );
        assert_eq!(
            estimate_peak_mem_bw_gbs("Radeon 8060S", "AMD RYZEN AI MAX+ 395"),
            Some(256.0)
        );
        assert_eq!(
            estimate_peak_mem_bw_gbs("NVIDIA GeForce RTX 4090", ""),
            Some(1008.0)
        );
        assert_eq!(estimate_peak_mem_bw_gbs("", "Apple M4 Max"), Some(546.0));
        assert_eq!(
            estimate_peak_mem_bw_gbs("NVIDIA GeForce RTX 4070 Ti SUPER", ""),
            Some(672.0)
        );
        assert_eq!(
            estimate_peak_mem_bw_gbs("NVIDIA GeForce RTX 3090 Ti", ""),
            Some(1008.0)
        );
        let nv9 = parse_nvidia_smi(
            "NVIDIA GeForce RTX 4090, 42, 19375, 24564, 58, 215.4, 450.0, 2520, 10501\n",
        );
        assert_eq!(nv9[0].clock_mhz, Some(2520));
        assert_eq!(nv9[0].mem_clock_mhz, Some(10501));
        let nv_na = parse_nvidia_smi(
            "NVIDIA GeForce RTX 4090, 10, 1000, 24564, 40, [N/A], 450.0, [N/A], [N/A]\n",
        );
        assert_eq!(nv_na[0].clock_mhz, None);
        assert_eq!(nv_na[0].mem_clock_mhz, None);
    }

    #[test]
    fn parses_apple_silicon_ioaccelerator_and_m5_bandwidth() {
        let ioreg = r#"
+-o AGXAcceleratorG17G  <class AGXAcceleratorG17G, id 0x100000834, registered>
    {
      "MetalPluginName" = "AGXMetalG17G"
      "PerformanceStatistics" = {"In use system memory (driver)"=0,"Alloc system memory"=743194624,"Tiler Utilization %"=3,"Renderer Utilization %"=7,"Device Utilization %"=7,"In use system memory"=381747200}
      "model" = "Apple M5"
      "gpu-core-count" = 10
    }
"#;
        let total = 24u64 * 1024 * 1024 * 1024;
        let gpus = parse_apple_ioaccelerator(ioreg, total, "Apple M5");
        assert_eq!(gpus.len(), 1);
        assert_eq!(gpus[0].name, "Apple M5 (10-core)");
        assert_eq!(gpus[0].util_pct, 7.0);
        assert_eq!(gpus[0].vram_used, 381_747_200);
        assert_eq!(gpus[0].vram_total, total);
        assert_eq!(gpus[0].mem_label, "Unified");
        assert_eq!(gpus[0].source, "IOAccelerator");
        assert_eq!(gpus[0].mem_bw_gbs, Some(153.0));
    }

    #[test]
    fn parses_macos_block_storage_io_and_matches_apfs_mounts() {
        let ioreg = r#"
+-o IOBlockStorageDriver  <class IOBlockStorageDriver, id 0x10000090c>
  |   "IOClass" = "IOBlockStorageDriver"
  |   "Statistics" = {"Operations (Write)"=105714,"Bytes (Read)"=5288665088,"Bytes (Write)"=2792505344,"Operations (Read)"=159639}
        "BSD Name" = "disk0"
+-o IOBlockStorageDriver  <class IOBlockStorageDriver, id 0x100000999>
  |   "Statistics" = {"Bytes (Read)"=1048576,"Bytes (Write)"=2097152}
        "BSD Name" = "disk4"
"#;
        let disks = parse_macos_block_storage_io(ioreg);
        assert_eq!(disks.get("disk0"), Some(&(5_288_665_088, 2_792_505_344)));
        assert_eq!(disks.get("disk4"), Some(&(1_048_576, 2_097_152)));
        assert_eq!(
            match_mount_disk("/dev/disk3s1s1", "/", &disks).as_deref(),
            Some("disk0")
        );
        assert_eq!(
            match_mount_disk("/dev/disk4s1", "/Volumes/Scratch", &disks).as_deref(),
            Some("disk4")
        );
    }
}
