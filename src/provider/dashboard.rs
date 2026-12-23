//! Dashboard landing provider: a responsive grid of live summary cards for every panel.
//!
//! Slice 1 renders the 12-card grid (11 operational panels + System Status) with capability-aware
//! summaries and keyboard/mouse navigation. Slice 2 adds a non-blocking background collector that
//! polls fast `/proc`/GPU/disk/net metrics (~1.5s) and slower CLI probes (~6s) asynchronously.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;
use ratatui::layout::Constraint;

use crate::caps::{self, Cap, Caps};
use crate::config::Config;
use crate::provider::perf::{self, CpuTimes};

use super::{ActionDef, Column, Item, ItemKind, Nav, Outcome, Provider, Source};

/// Visual tone for a card badge or metric line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DashTone {
    Normal,
    Ok,
    Warn,
    Bad,
    Dim,
    Accent,
}

/// One card in the Dashboard grid.
#[derive(Clone, Debug)]
pub struct DashCard {
    #[allow(dead_code)]
    pub key: &'static str,
    pub target: Option<Source>,
    pub title: &'static str,
    pub badge: String,
    pub badge_tone: DashTone,
    pub lines: Vec<(String, DashTone)>,
    /// Optional 0.0..=1.0 utilization meter rendered on the card (CPU, GPU, RAM, disk, job).
    pub meter: Option<f64>,
    /// `(active_page, total_pages)` when this card rotates between multiple metric views.
    pub page: Option<(usize, usize)>,
    pub available: bool,
    pub unavailable_reason: Option<String>,
}

/// Live telemetry collected asynchronously in the background.
#[derive(Clone, Debug, Default)]
pub struct DashSnapshot {
    pub cpu_pct: Option<f64>,
    pub load_1m: Option<f64>,
    pub mem_used: Option<u64>,
    pub mem_total: Option<u64>,
    pub gpu_pct: Option<f64>,
    pub gpu_temp: Option<f64>,
    pub gpu_vram: Option<(u64, u64)>,

    pub proc_total: Option<usize>,
    pub top_proc: Option<String>,

    pub svc_active: Option<usize>,
    pub svc_failed: Option<usize>,

    pub ctr_running: Option<usize>,
    pub ctr_stopped: Option<usize>,

    pub k8s_ctx: Option<String>,
    pub k8s_ready: Option<usize>,
    pub k8s_total: Option<usize>,
    pub k8s_unhealthy: Option<usize>,

    pub net_iface: Option<String>,
    pub net_rx_bps: Option<f64>,
    pub net_tx_bps: Option<f64>,
    pub net_ports: Option<usize>,

    pub cwd_free_bytes: Option<u64>,
    pub cwd_total_bytes: Option<u64>,

    pub app_count: Option<usize>,
}

/// Live app/session state passed from `App` on refresh.
#[derive(Clone, Debug, Default)]
pub struct DashLiveState {
    pub cwd: PathBuf,
    pub llm_models_count: usize,
    pub llm_model_missing: bool,
    pub llm_top_bench: Option<(String, usize, usize, Option<f64>)>,
    pub jobs_active: usize,
    pub jobs_done: usize,
    pub jobs_running_label: Option<String>,
    pub last_search: Option<(String, usize)>,
}

/// Synchronous app/session context merged with `DashSnapshot` on rebuild.
#[derive(Clone, Debug, Default)]
pub struct DashContext {
    pub caps: Option<Caps>,
    pub cwd: PathBuf,
    pub bookmarks_count: usize,
    pub llm_model: String,
    pub llm_models_count: usize,
    pub llm_model_missing: bool,
    pub llm_top_bench: Option<(String, usize, usize, Option<f64>)>,
    pub jobs_active: usize,
    pub jobs_done: usize,
    pub jobs_running_label: Option<String>,
    pub last_search: Option<(String, usize)>,
    pub skin: String,
}

type NetSample = (Instant, Vec<(String, u64, u64)>);
#[cfg(not(target_os = "macos"))]
type ProcSample = (Instant, std::collections::HashMap<(u32, u64), u64>);
#[cfg(target_os = "macos")]
type ProcSample = ();

struct Collector {
    snapshot: Arc<Mutex<DashSnapshot>>,
    shared_caps: Arc<Mutex<Option<Caps>>>,
    shared_cwd: Arc<Mutex<PathBuf>>,
    wake: Arc<(Mutex<(bool, bool)>, Condvar)>,
    stop: Arc<AtomicBool>,
}

impl Collector {
    fn start(cwd: PathBuf) -> Self {
        let snapshot = Arc::new(Mutex::new(DashSnapshot::default()));
        let shared_caps = Arc::new(Mutex::new(None));
        let shared_cwd = Arc::new(Mutex::new(cwd));
        let wake = Arc::new((Mutex::new((false, false)), Condvar::new()));
        let stop = Arc::new(AtomicBool::new(false));

        let snap_w = Arc::clone(&snapshot);
        let caps_w = Arc::clone(&shared_caps);
        let cwd_w = Arc::clone(&shared_cwd);
        let wake_w = Arc::clone(&wake);
        let stop_w = Arc::clone(&stop);

        let _ = thread::Builder::new()
            .name("dash-collector".into())
            .spawn(move || {
                let mut prev_cpu: Option<CpuTimes> = None;
                let mut prev_net: Option<NetSample> = None;
                let mut prev_procs: Option<ProcSample> = None;
                let mut last_slow = Instant::now() - Duration::from_secs(60);
                let mut force_slow = true;
                let mut cached_apps: Option<usize> = None;

                while !stop_w.load(Ordering::Acquire) {
                    let cwd_now = cwd_w
                        .lock()
                        .map(|g| g.clone())
                        .unwrap_or_else(|_| PathBuf::from("/"));
                    let caps_now = caps_w.lock().ok().and_then(|g| g.clone());

                    let fast = collect_fast(&mut prev_cpu, &mut prev_net, &mut prev_procs, &cwd_now);
                    if stop_w.load(Ordering::Acquire) {
                        break;
                    }
                    let run_slow = force_slow || last_slow.elapsed() >= Duration::from_secs(6);
                    force_slow = false;

                    let slow = if run_slow {
                        last_slow = Instant::now();
                        if cached_apps.is_none() {
                            cached_apps = super::apps::AppsProvider::new()
                                .ok()
                                .map(|p| p.app_count());
                        }
                        Some(collect_slow(caps_now.as_ref(), cached_apps, &stop_w))
                    } else {
                        None
                    };
                    if stop_w.load(Ordering::Acquire) {
                        break;
                    }

                    if let Ok(mut s) = snap_w.lock() {
                        s.cpu_pct = fast.cpu_pct.or(s.cpu_pct);
                        s.load_1m = fast.load_1m.or(s.load_1m);
                        s.mem_used = fast.mem_used.or(s.mem_used);
                        s.mem_total = fast.mem_total.or(s.mem_total);
                        s.gpu_pct = fast.gpu_pct;
                        s.gpu_temp = fast.gpu_temp;
                        s.gpu_vram = fast.gpu_vram;
                        s.proc_total = fast.proc_total.or(s.proc_total);
                        s.top_proc = fast.top_proc.or(s.top_proc.take());
                        s.net_iface = fast.net_iface.or(s.net_iface.take());
                        s.net_rx_bps = fast.net_rx_bps.or(s.net_rx_bps);
                        s.net_tx_bps = fast.net_tx_bps.or(s.net_tx_bps);
                        s.net_ports = fast.net_ports.or(s.net_ports);
                        s.cwd_free_bytes = fast.cwd_free_bytes.or(s.cwd_free_bytes);
                        s.cwd_total_bytes = fast.cwd_total_bytes.or(s.cwd_total_bytes);

                        if let Some(sl) = slow {
                            s.svc_active = sl.svc_active;
                            s.svc_failed = sl.svc_failed;
                            s.ctr_running = sl.ctr_running;
                            s.ctr_stopped = sl.ctr_stopped;
                            s.k8s_ctx = sl.k8s_ctx;
                            s.k8s_ready = sl.k8s_ready;
                            s.k8s_total = sl.k8s_total;
                            s.k8s_unhealthy = sl.k8s_unhealthy;
                            s.app_count = sl.app_count;
                        }
                    }

                    let (lock, cv) = &*wake_w;
                    if let Ok(mut guard) = lock.lock() {
                        if !guard.0 && !stop_w.load(Ordering::Relaxed) {
                            let (g, _) = cv
                                .wait_timeout(guard, Duration::from_millis(1500))
                                .unwrap_or_else(|e| e.into_inner());
                            guard = g;
                        }
                        if guard.1 {
                            force_slow = true;
                        }
                        *guard = (false, false);
                    }
                }
            })
            .ok();

        Self {
            snapshot,
            shared_caps,
            shared_cwd,
            wake,
            stop,
        }
    }

    fn trigger(&self, include_slow: bool) {
        let (lock, cv) = &*self.wake;
        if let Ok(mut guard) = lock.lock() {
            guard.0 = true;
            guard.1 |= include_slow;
            cv.notify_all();
        }
    }
}

impl Drop for Collector {
    fn drop(&mut self) {
        // Signal the detached collector to stop immediately without blocking the UI thread
        // on `join()` if a CLI probe (`docker`/`systemctl`/`kubectl`) is mid-flight.
        self.stop.store(true, Ordering::Release);
        self.trigger(false);
    }
}

pub struct DashboardProvider {
    cards: Vec<DashCard>,
    items: Vec<Item>,
    host: String,
    ctx: DashContext,
    snapshot: DashSnapshot,
    collector: Option<Collector>,
    started: Instant,
    phase_override: Option<usize>,
}

impl DashboardProvider {
    pub fn new(host: impl Into<String>) -> Self {
        let collector = (!cfg!(test)).then(|| Collector::start(PathBuf::from("/")));
        let mut p = Self {
            cards: Vec::new(),
            items: Vec::new(),
            host: host.into(),
            ctx: DashContext::default(),
            snapshot: DashSnapshot::default(),
            collector,
            started: Instant::now(),
            phase_override: None,
        };
        p.rebuild_cards();
        p
    }

    /// Update card availability and app-side metadata (caps, config, cwd, jobs, bench, search).
    pub fn sync_context(&mut self, caps: &Caps, config: &Config, cwd: &Path) {
        self.ctx.caps = Some(caps.clone());
        self.ctx.cwd = cwd.to_path_buf();
        self.ctx.bookmarks_count = config.bookmarks.len();
        self.ctx.llm_model = config.llm_model.clone();
        self.ctx.skin = config.skin.clone();

        if let Some(col) = &self.collector {
            if let Ok(mut g) = col.shared_caps.lock() {
                *g = Some(caps.clone());
            }
            if let Ok(mut g) = col.shared_cwd.lock() {
                *g = cwd.to_path_buf();
            }
        }
        self.rebuild_cards();
    }

    /// Sync live app state that lives outside the background collector (jobs, LLM models/bench, search).
    pub fn sync_live_state(&mut self, live: &DashLiveState) {
        self.ctx.llm_models_count = live.llm_models_count;
        self.ctx.llm_model_missing = live.llm_model_missing;
        self.ctx.llm_top_bench = live.llm_top_bench.clone();
        self.ctx.jobs_active = live.jobs_active;
        self.ctx.jobs_done = live.jobs_done;
        self.ctx.jobs_running_label = live.jobs_running_label.clone();
        self.ctx.last_search = live.last_search.clone();
        self.rebuild_cards();
    }

    /// Inject a snapshot directly (primarily for deterministic unit tests).
    #[cfg(test)]
    pub fn set_snapshot_for_test(&mut self, snapshot: DashSnapshot) {
        self.snapshot = snapshot;
        self.rebuild_cards();
    }

    /// Pin the metric rotation phase in tests to inspect each rotating card page deterministically.
    #[cfg(test)]
    pub fn set_phase_for_test(&mut self, phase: usize) {
        self.phase_override = Some(phase);
        self.rebuild_cards();
    }

    fn current_phase(&self) -> usize {
        self.phase_override
            .unwrap_or_else(|| (self.started.elapsed().as_secs() / 3) as usize)
    }

    fn rebuild_cards(&mut self) {
        let caps = self.ctx.caps.as_ref();
        let snap = &self.snapshot;
        let phase = self.current_phase();

        let cap_state = |src: Source| -> (bool, Option<String>, &'static str, DashTone) {
            let Some(caps) = caps else {
                return (true, None, "READY", DashTone::Ok);
            };
            match src.needs(caps) {
                Some(Cap::Missing(why)) => (false, Some(why.clone()), "UNAVAIL", DashTone::Dim),
                Some(Cap::Warn(why)) => (true, Some(why.clone()), "WARN", DashTone::Warn),
                Some(Cap::Unknown) => (true, None, "...", DashTone::Dim),
                Some(Cap::Ok(_)) => (true, None, "OK", DashTone::Ok),
                None => {
                    if src == Source::Agent {
                        match &caps.llm {
                            Cap::Missing(why) => {
                                (true, Some(why.clone()), "OFFLINE", DashTone::Warn)
                            }
                            Cap::Warn(why) => (true, Some(why.clone()), "WARN", DashTone::Warn),
                            Cap::Unknown => (true, None, "...", DashTone::Dim),
                            Cap::Ok(_) => (true, None, "ONLINE", DashTone::Ok),
                        }
                    } else {
                        (true, None, "OK", DashTone::Ok)
                    }
                }
            }
        };

        let cwd_str = if self.ctx.cwd.as_os_str().is_empty() {
            "~".to_string()
        } else {
            crate::provider::sanitize(&self.ctx.cwd.display().to_string())
        };
        let model_str = if self.ctx.llm_model.trim().is_empty() {
            "local".to_string()
        } else {
            crate::provider::sanitize(&self.ctx.llm_model)
        };
        let skin_str = if self.ctx.skin.trim().is_empty() {
            "Rusty".to_string()
        } else {
            crate::theme::Theme::by_name_for(&self.ctx.skin, crate::theme::TermCaps::full())
                .map(|t| t.name.to_string())
                .unwrap_or_else(|| crate::provider::sanitize(&self.ctx.skin))
        };
        let has_fast_sample = snap.mem_total.is_some()
            || snap.cwd_total_bytes.is_some()
            || snap.cpu_pct.is_some()
            || snap.proc_total.is_some();

        // 1. Performance (rotates CPU -> GPU -> RAM)
        let (perf_lines, perf_meter, perf_page) = {
            let cpu_line = match (snap.cpu_pct, snap.load_1m) {
                (Some(c), Some(l)) => format!("CPU {c:.0}% · load {l:.2}"),
                (Some(c), None) => format!("CPU {c:.0}%"),
                _ => "CPU / load …".into(),
            };
            let gpu_line = match (snap.gpu_pct, snap.gpu_temp, snap.gpu_vram) {
                (Some(g), Some(t), Some((used, tot))) if tot > 0 => format!(
                    "GPU {g:.0}% · {t:.0}C · {}/{}",
                    perf::bytes(used as f64),
                    perf::bytes(tot as f64)
                ),
                (Some(g), Some(t), _) => format!("GPU {g:.0}% · {t:.0}C"),
                (Some(g), None, Some((used, tot))) if tot > 0 => format!(
                    "GPU {g:.0}% · {}/{}",
                    perf::bytes(used as f64),
                    perf::bytes(tot as f64)
                ),
                (Some(g), None, _) => format!("GPU {g:.0}%"),
                _ if !has_fast_sample => "GPU …".into(),
                _ => "No GPU".into(),
            };
            let mem_line = match (snap.mem_used, snap.mem_total) {
                (Some(u), Some(t)) if t > 0 => {
                    let pct = (u as f64 / t as f64) * 100.0;
                    format!(
                        "RAM {}/{} ({pct:.0}%)",
                        perf::bytes(u as f64),
                        perf::bytes(t as f64)
                    )
                }
                _ => "RAM …".into(),
            };
            let pages = [
                (
                    vec![
                        (cpu_line.clone(), DashTone::Accent),
                        (gpu_line.clone(), DashTone::Normal),
                    ],
                    snap.cpu_pct.map(|c| (c / 100.0).clamp(0.0, 1.0)),
                ),
                (
                    vec![
                        (gpu_line.clone(), DashTone::Accent),
                        (cpu_line.clone(), DashTone::Normal),
                    ],
                    snap.gpu_pct.map(|g| (g / 100.0).clamp(0.0, 1.0)),
                ),
                (
                    vec![
                        (mem_line, DashTone::Accent),
                        (cpu_line, DashTone::Normal),
                    ],
                    match (snap.mem_used, snap.mem_total) {
                        (Some(u), Some(t)) if t > 0 => Some((u as f64 / t as f64).clamp(0.0, 1.0)),
                        _ => None,
                    },
                ),
            ];
            let idx = phase % pages.len();
            (pages[idx].0.clone(), pages[idx].1, Some((idx, pages.len())))
        };

        // 2. Processes
        let proc_lines = vec![
            (
                snap.proc_total
                    .map(|n| {
                        format!(
                            "{n} process{}",
                            if n == 1 { "" } else { "es" }
                        )
                    })
                    .unwrap_or_else(|| "Processes …".into()),
                DashTone::Accent,
            ),
            (
                snap.top_proc
                    .as_ref()
                    .map(|s| format!("top: {}", crate::provider::sanitize(s)))
                    .unwrap_or_else(|| "TERM / KILL / nice".into()),
                DashTone::Normal,
            ),
            ("Enter to inspect".into(), DashTone::Dim),
        ];

        // 3. Services
        let (svc_badge_ov, svc_lines) = match (snap.svc_active, snap.svc_failed) {
            (Some(act), Some(fail)) => {
                let badge = if fail > 0 {
                    Some((format!("{fail}!"), DashTone::Bad))
                } else {
                    Some(("OK".into(), DashTone::Ok))
                };
                let l2 = if fail > 0 {
                    (
                        format!(
                            "{fail} failed unit{}",
                            if fail == 1 { "" } else { "s" }
                        ),
                        DashTone::Bad,
                    )
                } else {
                    ("0 failed units".into(), DashTone::Ok)
                };
                (
                    badge,
                    vec![
                        (format!("{act} running"), DashTone::Accent),
                        l2,
                        ("Start / Stop / Logs".into(), DashTone::Dim),
                    ],
                )
            }
            _ => (
                None,
                vec![
                    (
                        if cfg!(target_os = "macos") {
                            "launchd services"
                        } else {
                            "systemd units"
                        }
                        .into(),
                        DashTone::Accent,
                    ),
                    ("Start / Stop / Logs".into(), DashTone::Normal),
                    ("Enter to open".into(), DashTone::Dim),
                ],
            ),
        };

        // 4. Containers
        let (ctr_badge_ov, ctr_lines) = match (snap.ctr_running, snap.ctr_stopped) {
            (Some(run), Some(stop)) => (
                Some((format!("{run} up"), if run > 0 { DashTone::Ok } else { DashTone::Dim })),
                vec![
                    (format!("{run} running · {stop} stopped"), DashTone::Accent),
                    ("Containers · Images · Vols".into(), DashTone::Normal),
                    ("Logs / Shell / Stats".into(), DashTone::Dim),
                ],
            ),
            _ => (
                None,
                vec![
                    ("Docker · Images · Vols".into(), DashTone::Accent),
                    ("Logs / Shell / Stats".into(), DashTone::Normal),
                    ("Enter to open".into(), DashTone::Dim),
                ],
            ),
        };

        // 5. Kubernetes
        let (k8s_badge_ov, k8s_lines) = match (&snap.k8s_ctx, snap.k8s_ready, snap.k8s_total) {
            (ctx, Some(ready), Some(total)) => {
                let un = snap.k8s_unhealthy.unwrap_or(0);
                let badge = if un > 0 {
                    Some((format!("{un}!"), DashTone::Bad))
                } else {
                    Some((format!("{ready}/{total}"), DashTone::Ok))
                };
                let ctx_line = ctx
                    .as_ref()
                    .map(|c| format!("ctx: {}", crate::provider::sanitize(c)))
                    .unwrap_or_else(|| "Kubernetes".into());
                let pod_line = if un > 0 {
                    (format!("{ready}/{total} ready · {un} warn"), DashTone::Bad)
                } else {
                    (format!("{ready}/{total} pods ready"), DashTone::Ok)
                };
                (
                    badge,
                    vec![
                        (ctx_line, DashTone::Accent),
                        pod_line,
                        ("YAML / Logs / Scale".into(), DashTone::Dim),
                    ],
                )
            }
            (Some(ctx), _, _) => (
                None,
                vec![
                    (format!("ctx: {}", crate::provider::sanitize(ctx)), DashTone::Accent),
                    ("Pods · Workloads · Svc".into(), DashTone::Normal),
                    ("Enter to open".into(), DashTone::Dim),
                ],
            ),
            _ => (
                None,
                vec![
                    ("Contexts · Pods · Svc".into(), DashTone::Accent),
                    ("YAML / Logs / Scale".into(), DashTone::Normal),
                    ("Enter to open".into(), DashTone::Dim),
                ],
            ),
        };

        // 6. Network (rotates throughput -> ports/shares)
        let (net_lines, net_page) = {
            let rate = match (&snap.net_iface, snap.net_rx_bps, snap.net_tx_bps) {
                (Some(iface), Some(rx), Some(tx)) => format!(
                    "{} ↓{}/s ↑{}/s",
                    crate::provider::sanitize(iface),
                    perf::bytes(rx),
                    perf::bytes(tx)
                ),
                (Some(iface), _, _) => format!("IF: {}", crate::provider::sanitize(iface)),
                _ => "IFs · Ports · SMB".into(),
            };
            let ports = snap
                .net_ports
                .map(|p| {
                    format!(
                        "{p} listening port{}",
                        if p == 1 { "" } else { "s" }
                    )
                })
                .unwrap_or_else(|| "Shares & sockets".into());
            let pages = [
                vec![
                    (rate.clone(), DashTone::Accent),
                    (ports.clone(), DashTone::Normal),
                    ("Enter to open".into(), DashTone::Dim),
                ],
                vec![
                    (ports, DashTone::Accent),
                    (rate, DashTone::Normal),
                    ("F5 mount · F6 probe".into(), DashTone::Dim),
                ],
            ];
            let idx = phase % pages.len();
            (pages[idx].clone(), Some((idx, pages.len())))
        };

        // 7. Files (rotates disk free -> bookmarks/sort)
        let (files_lines, files_meter, files_page) = {
            let disk = match (snap.cwd_free_bytes, snap.cwd_total_bytes) {
                (Some(f), Some(t)) if t > 0 => format!(
                    "{} free / {}",
                    perf::bytes(f as f64),
                    perf::bytes(t as f64)
                ),
                _ => "Dual-pane · Archives".into(),
            };
            let disk_frac = match (snap.cwd_free_bytes, snap.cwd_total_bytes) {
                (Some(f), Some(t)) if t > 0 => {
                    Some((t.saturating_sub(f) as f64 / t as f64).clamp(0.0, 1.0))
                }
                _ => None,
            };
            let bm = if self.ctx.bookmarks_count > 0 {
                format!(
                    "{} bookmark{} · Alt+S sort",
                    self.ctx.bookmarks_count,
                    if self.ctx.bookmarks_count == 1 { "" } else { "s" }
                )
            } else {
                "Ctrl+B bookmarks · Alt+S sort".into()
            };
            let pages = [
                vec![(cwd_str.clone(), DashTone::Accent), (disk, DashTone::Normal)],
                vec![(cwd_str, DashTone::Accent), (bm, DashTone::Normal)],
            ];
            let idx = phase % pages.len();
            let meter = (idx == 0).then_some(disk_frac).flatten();
            (pages[idx].clone(), meter, Some((idx, pages.len())))
        };

        // 8. Jobs
        let (jobs_badge_ov, jobs_lines) = {
            let badge = if self.ctx.jobs_active > 0 {
                Some((format!("{} RUN", self.ctx.jobs_active), DashTone::Accent))
            } else {
                None
            };
            let l1 = if let Some(lbl) = &self.ctx.jobs_running_label {
                crate::provider::sanitize(lbl)
            } else if self.ctx.jobs_active > 0 {
                format!("{} running", self.ctx.jobs_active)
            } else {
                "0 active jobs".into()
            };
            let l2 = format!("{} finished in store", self.ctx.jobs_done);
            (
                badge,
                vec![
                    (l1, DashTone::Accent),
                    (l2, DashTone::Normal),
                    ("Survives Ctrl+Q / SSH".into(), DashTone::Dim),
                ],
            )
        };

        // 9. Agent (rotates model/server -> top bench score)
        let (agent_badge_ov, agent_lines, agent_page) = {
            let badge_ov = self
                .ctx
                .llm_model_missing
                .then(|| ("MODEL?".to_string(), DashTone::Warn));
            let (p0_l1, p0_l2, p0_l3) = if self.ctx.llm_model_missing {
                (
                    (model_str.clone(), DashTone::Warn),
                    (
                        format!(
                            "not on server ({} live)",
                            self.ctx.llm_models_count
                        ),
                        DashTone::Warn,
                    ),
                    ("F5 pick model · F7 Bench".into(), DashTone::Dim),
                )
            } else {
                let srv = if self.ctx.llm_models_count > 0 {
                    format!(
                        "{} model{} on server",
                        self.ctx.llm_models_count,
                        if self.ctx.llm_models_count == 1 { "" } else { "s" }
                    )
                } else {
                    "35 gated tools · MCP".into()
                };
                (
                    (model_str.clone(), DashTone::Accent),
                    (srv, DashTone::Normal),
                    ("F7 Bench · F6 Board".into(), DashTone::Dim),
                )
            };
            let bench = if let Some((m, p, tot, tps)) = &self.ctx.llm_top_bench {
                let speed = tps.map(|v| format!(" · {v:.0} t/s")).unwrap_or_default();
                format!("top: {p}/{tot} {}{speed}", crate::provider::sanitize(m))
            } else {
                "F7 Bench · F6 Board".into()
            };
            let pages = [
                vec![p0_l1, p0_l2, p0_l3],
                vec![
                    (bench, DashTone::Accent),
                    (
                        model_str,
                        if self.ctx.llm_model_missing {
                            DashTone::Warn
                        } else {
                            DashTone::Normal
                        },
                    ),
                    ("F6 Board · Enter chat".into(), DashTone::Dim),
                ],
            ];
            let idx = phase % pages.len();
            (badge_ov, pages[idx].clone(), Some((idx, pages.len())))
        };

        // 10. Search
        let search_lines = if let Some((q, hits)) = &self.ctx.last_search {
            vec![
                (format!("last: {}", crate::provider::sanitize(q)), DashTone::Accent),
                (
                    format!(
                        "{hits} match{}",
                        if *hits == 1 { "" } else { "es" }
                    ),
                    DashTone::Normal,
                ),
                ("Ctrl+F new search".into(), DashTone::Dim),
            ]
        } else {
            vec![
                ("Names & content grep".into(), DashTone::Accent),
                ("Regex · Globs · F9".into(), DashTone::Normal),
                ("Ctrl+F or Enter".into(), DashTone::Dim),
            ]
        };

        // 11. Apps
        let apps_lines = vec![
            (
                snap.app_count
                    .map(|n| {
                        format!(
                            "{n} {}{}",
                            if cfg!(target_os = "macos") {
                                "installed app"
                            } else {
                                "desktop launcher"
                            },
                            if n == 1 { "" } else { "s" }
                        )
                    })
                    .unwrap_or_else(|| {
                        if cfg!(target_os = "macos") {
                            "Installed apps"
                        } else {
                            "Desktop launchers"
                        }
                        .into()
                    }),
                DashTone::Accent,
            ),
            (
                if cfg!(target_os = "macos") {
                    ".app · Cargo · Homebrew"
                } else {
                    ".desktop · Cargo · CLI"
                }
                .into(),
                DashTone::Normal,
            ),
            ("Enter to open".into(), DashTone::Dim),
        ];

        // 12. System Status
        let sys_lines = vec![
            (
                format!("Host: {}", crate::provider::sanitize(&self.host)),
                DashTone::Accent,
            ),
            (format!("Skin: {skin_str}"), DashTone::Normal),
            ("Enter for Status".into(), DashTone::Dim),
        ];

        type CardDef = (
            &'static str,
            Option<Source>,
            &'static str,
            Option<(String, DashTone)>,
            Option<f64>,
            Option<(usize, usize)>,
            Vec<(String, DashTone)>,
        );
        let defs: [CardDef; 12] = [
            ("performance", Some(Source::Performance), "Performance", None, perf_meter, perf_page, perf_lines),
            ("processes", Some(Source::Processes), "Processes", None, None, None, proc_lines),
            ("services", Some(Source::Services), "Services", svc_badge_ov, None, None, svc_lines),
            ("containers", Some(Source::Containers), "Containers", ctr_badge_ov, None, None, ctr_lines),
            ("kubernetes", Some(Source::Kubernetes), "Kubernetes", k8s_badge_ov, None, None, k8s_lines),
            ("network", Some(Source::Network), "Network", None, None, net_page, net_lines),
            ("files", Some(Source::Files), "Files", None, files_meter, files_page, files_lines),
            ("jobs", Some(Source::Jobs), "Jobs", jobs_badge_ov, None, None, jobs_lines),
            ("agent", Some(Source::Agent), "Agent & Bench", agent_badge_ov, None, agent_page, agent_lines),
            ("search", Some(Source::Find), "Search", None, None, None, search_lines),
            ("apps", Some(Source::Apps), "Applications", None, None, None, apps_lines),
            ("system", None, "System Status", None, None, None, sys_lines),
        ];

        self.cards.clear();
        self.items.clear();

        for (key, target, title, badge_override, mut meter, mut page, mut lines) in defs {
            let (available, unavailable_reason, default_badge, default_tone) = match target {
                Some(src) => cap_state(src),
                None => {
                    let (ok, warn, miss) = caps
                        .map(|c| {
                            let list = c.list();
                            (
                                list.iter().filter(|(_, x)| matches!(x, Cap::Ok(_))).count(),
                                list.iter().filter(|(_, x)| matches!(x, Cap::Warn(_))).count(),
                                list.iter().filter(|(_, x)| matches!(x, Cap::Missing(_))).count(),
                            )
                        })
                        .unwrap_or((0, 0, 0));
                    if miss > 0 || warn > 0 {
                        (true, None, "CHECK", DashTone::Warn)
                    } else if ok > 0 {
                        (true, None, "HEALTHY", DashTone::Ok)
                    } else {
                        (true, None, "HOST", DashTone::Ok)
                    }
                }
            };

            let (badge, badge_tone) = if !available {
                if let Some(why) = &unavailable_reason {
                    lines = vec![
                        ("Unavailable".into(), DashTone::Dim),
                        (crate::provider::sanitize(why), DashTone::Dim),
                    ];
                }
                meter = None;
                page = None;
                (default_badge.to_string(), default_tone)
            } else if let Some((b, bt)) = badge_override {
                (b, bt)
            } else {
                (default_badge.to_string(), default_tone)
            };

            let summary = lines.first().map(|(s, _)| s.clone()).unwrap_or_default();
            self.items.push(Item {
                key: key.to_string(),
                name: title.to_string(),
                cols: vec![badge.clone(), summary],
                kind: if !available {
                    ItemKind::Dim
                } else if matches!(badge_tone, DashTone::Warn) {
                    ItemKind::Warn
                } else if matches!(badge_tone, DashTone::Bad) {
                    ItemKind::Bad
                } else {
                    ItemKind::Ok
                },
            });
            self.cards.push(DashCard {
                key,
                target,
                title,
                badge,
                badge_tone,
                lines,
                meter,
                page,
                available,
                unavailable_reason,
            });
        }
    }
}

fn collect_fast(
    prev_cpu: &mut Option<CpuTimes>,
    prev_net: &mut Option<NetSample>,
    prev_procs: &mut Option<ProcSample>,
    cwd: &Path,
) -> DashSnapshot {
    let mut s = DashSnapshot::default();

    #[cfg(target_os = "linux")]
    {
        if let Ok(stat) = std::fs::read_to_string("/proc/stat")
            && let Some(cur) = perf::parse_stat(&stat).into_iter().next()
        {
            if let Some(prev) = *prev_cpu {
                s.cpu_pct = perf::busy_between(prev, cur);
            }
            *prev_cpu = Some(cur);
        }
        if let Ok(mem) = std::fs::read_to_string("/proc/meminfo") {
            let m = perf::parse_meminfo(&mem);
            if m.total > 0 {
                s.mem_used = Some(m.total.saturating_sub(m.available));
                s.mem_total = Some(m.total);
            }
        }
        if let Ok(load) = std::fs::read_to_string("/proc/loadavg")
            && let Some(l) = perf::parse_loadavg(&load)
        {
            s.load_1m = Some(l[0]);
        }
        if let Ok(nd) = std::fs::read_to_string("/proc/net/dev") {
            let cur: Vec<(String, u64, u64)> = perf::parse_net_dev(&nd)
                .into_iter()
                .filter(|(n, _, _)| n != "lo")
                .collect();
            apply_net_sample(prev_net, cur, &mut s);
        }
        s.net_ports = count_listening_ports_proc();
    }

    #[cfg(target_os = "macos")]
    {
        if let Some(cur) = perf::read_macos_cpu_times().into_iter().next() {
            if let Some(prev) = *prev_cpu {
                s.cpu_pct = perf::busy_between(prev, cur);
            }
            *prev_cpu = Some(cur);
        }
        let m = perf::read_macos_mem();
        if m.total > 0 {
            s.mem_used = Some(m.total.saturating_sub(m.available));
            s.mem_total = Some(m.total);
        }
        if let Some(l) = perf::read_macos_loadavg() {
            s.load_1m = Some(l[0]);
        }
        if let Ok(out) =
            caps::output_within(Command::new("netstat").args(["-ibn"]), Duration::from_secs(2))
            && out.status.success()
        {
            let cur = macos_net_counters_from_netstat(&String::from_utf8_lossy(&out.stdout));
            apply_net_sample(prev_net, cur, &mut s);
        }
        s.net_ports = count_listening_ports_macos();
    }

    // GPUs (NVIDIA / AMD APU / sysfs).
    let gpus = perf::query_gpus_now();
    if let Some(g) = gpus.first() {
        s.gpu_pct = Some(g.util_pct);
        s.gpu_temp = g.temp_c.map(f64::from);
        if g.vram_total > 0 {
            s.gpu_vram = Some((g.vram_used, g.vram_total));
        }
    }

    // Processes (count + top CPU process; direct `/proc` tick deltas on Linux, `/bin/ps` on macOS).
    let (ptot, ptop) = sample_processes_fast(prev_procs);
    s.proc_total = ptot;
    s.top_proc = ptop;

    // Disk free space on cwd.
    if let Some((free, total)) = statfs_space(cwd) {
        s.cwd_free_bytes = Some(free);
        s.cwd_total_bytes = Some(total);
    }

    s
}

fn collect_slow(
    caps: Option<&Caps>,
    cached_apps: Option<usize>,
    stop: &AtomicBool,
) -> DashSnapshot {
    let mut s = DashSnapshot {
        app_count: cached_apps,
        ..DashSnapshot::default()
    };
    if stop.load(Ordering::Acquire) {
        return s;
    }

    let allow = |cap: Option<&Cap>| !matches!(cap, Some(Cap::Missing(_)));

    // Services (systemd on Linux, launchd on macOS)
    #[cfg(not(target_os = "macos"))]
    if allow(caps.map(|c| &c.systemd)) && caps::in_path("systemctl") {
        let mut cmd = Command::new("systemctl");
        cmd.args([
            "list-units",
            "--type=service",
            "--all",
            "--no-legend",
            "--plain",
            "--no-pager",
        ]);
        if let Ok(out) = caps::output_within(&mut cmd, Duration::from_secs(2))
            && out.status.success()
        {
            let text = String::from_utf8_lossy(&out.stdout);
            let mut active = 0usize;
            let mut failed = 0usize;
            for line in text.lines() {
                let mut parts = line.split_whitespace();
                let _unit = parts.next();
                let _load = parts.next();
                let act = parts.next().unwrap_or("");
                let sub = parts.next().unwrap_or("");
                if act == "active" && sub == "running" {
                    active += 1;
                } else if act == "failed" {
                    failed += 1;
                }
            }
            s.svc_active = Some(active);
            s.svc_failed = Some(failed);
        }
    }

    #[cfg(target_os = "macos")]
    if allow(caps.map(|c| &c.systemd))
        && let Some((active, failed)) = super::services::macos_service_counts()
    {
        s.svc_active = Some(active);
        s.svc_failed = Some(failed);
    }

    if stop.load(Ordering::Acquire) {
        return s;
    }

    // docker containers
    if allow(caps.map(|c| &c.docker)) && caps::in_path("docker") {
        let mut cmd = Command::new("docker");
        cmd.args(["ps", "-a", "--format", "{{.State}}"]);
        if let Ok(out) = caps::output_within(&mut cmd, Duration::from_secs(2))
            && out.status.success()
        {
            let text = String::from_utf8_lossy(&out.stdout);
            let mut run = 0usize;
            let mut stop = 0usize;
            for line in text.lines() {
                if line.trim().eq_ignore_ascii_case("running") {
                    run += 1;
                } else if !line.trim().is_empty() {
                    stop += 1;
                }
            }
            s.ctr_running = Some(run);
            s.ctr_stopped = Some(stop);
        }
    }

    if stop.load(Ordering::Acquire) {
        return s;
    }

    // kubernetes context & pods
    if allow(caps.map(|c| &c.k8s)) && caps::in_path("kubectl") {
        let mut ctx_cmd = Command::new("kubectl");
        ctx_cmd.args(["config", "current-context"]);
        if let Ok(out) = caps::output_within(&mut ctx_cmd, Duration::from_secs(2))
            && out.status.success()
        {
            let c = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !c.is_empty() {
                s.k8s_ctx = Some(c);
            }
        }
        if stop.load(Ordering::Acquire) {
            return s;
        }
        let mut pods_cmd = Command::new("kubectl");
        pods_cmd.args(["get", "pods", "-A", "--no-headers"]);
        if let Ok(out) = caps::output_within(&mut pods_cmd, Duration::from_secs(3))
            && out.status.success()
        {
            let text = String::from_utf8_lossy(&out.stdout);
            let mut total = 0usize;
            let mut ready = 0usize;
            let mut unhealthy = 0usize;
            for line in text.lines() {
                let cols: Vec<&str> = line.split_whitespace().collect();
                if cols.len() < 4 {
                    continue;
                }
                total += 1;
                let status = cols[3];
                if status == "Running" || status == "Completed" || status == "Succeeded" {
                    ready += 1;
                } else {
                    unhealthy += 1;
                }
            }
            s.k8s_total = Some(total);
            s.k8s_ready = Some(ready);
            s.k8s_unhealthy = Some(unhealthy);
        }
    }

    s
}

fn apply_net_sample(
    prev_net: &mut Option<NetSample>,
    cur: Vec<(String, u64, u64)>,
    s: &mut DashSnapshot,
) {
    let now = Instant::now();
    if let Some((prev_t, ref prev)) = *prev_net {
        let dt = now.duration_since(prev_t).as_secs_f64();
        if dt > 0.1 {
            let mut best: Option<(String, f64, f64)> = None;
            for (name, rx, tx) in &cur {
                if let Some((_, prx, ptx)) = prev.iter().find(|(n, _, _)| n == name) {
                    let rxb = rx.saturating_sub(*prx) as f64 / dt;
                    let txb = tx.saturating_sub(*ptx) as f64 / dt;
                    let score = rxb + txb;
                    if best.as_ref().is_none_or(|(_, br, bt)| score > br + bt) {
                        best = Some((name.clone(), rxb, txb));
                    }
                }
            }
            if let Some((iface, rx, tx)) = best {
                s.net_iface = Some(iface);
                s.net_rx_bps = Some(rx);
                s.net_tx_bps = Some(tx);
            }
        }
    }
    if s.net_iface.is_none()
        && let Some((iface, _, _)) = cur
            .iter()
            .find(|(_, rx, tx)| *rx > 0 || *tx > 0)
            .or_else(|| cur.first())
    {
        s.net_iface = Some(iface.clone());
    }
    *prev_net = Some((now, cur));
}

#[cfg(any(target_os = "macos", test))]
fn macos_net_counters_from_netstat(text: &str) -> Vec<(String, u64, u64)> {
    let mut rows: Vec<(String, u64, u64)> = crate::net::parse_macos_netstat_ib(text)
        .into_iter()
        .filter(|(name, _)| name != "lo0")
        .map(|(name, (_, _, c))| (name, c.rx_bytes, c.tx_bytes))
        .collect();
    rows.sort_by(|(a, _, _), (b, _, _)| {
        let rank = |n: &str| -> u8 {
            if n.starts_with("en") {
                0
            } else if n.starts_with("utun")
                || n.starts_with("awdl")
                || n.starts_with("llw")
                || n.starts_with("anpi")
                || n.starts_with("ap")
                || n.starts_with("gif")
                || n.starts_with("stf")
                || n.starts_with("bridge")
            {
                2
            } else {
                1
            }
        };
        rank(a).cmp(&rank(b)).then_with(|| a.cmp(b))
    });
    rows
}

#[cfg(target_os = "macos")]
fn count_listening_ports_macos() -> Option<usize> {
    let out = caps::output_within(
        Command::new("lsof").args(["-nP", "-iTCP", "-sTCP:LISTEN"]),
        Duration::from_secs(2),
    )
    .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    Some(crate::net::parse_lsof_listeners(&text).len())
}

#[cfg(target_os = "linux")]
fn count_listening_ports_proc() -> Option<usize> {
    let mut ports = 0usize;
    for path in ["/proc/net/tcp", "/proc/net/tcp6"] {
        if let Ok(text) = std::fs::read_to_string(path) {
            for line in text.lines().skip(1) {
                if line.split_whitespace().nth(3) == Some("0A") {
                    ports += 1;
                }
            }
        }
    }
    Some(ports)
}

#[cfg(not(target_os = "macos"))]
fn sample_processes_fast(prev: &mut Option<ProcSample>) -> (Option<usize>, Option<String>) {
    let Ok(rd) = std::fs::read_dir("/proc") else {
        return (None, None);
    };
    // SAFETY: sysconf reads a kernel constant and has no preconditions.
    let tck = {
        let v = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        if v > 0 { v as f64 } else { 100.0 }
    };
    let now = Instant::now();
    let dt = prev
        .as_ref()
        .map(|(t, _)| now.duration_since(*t).as_secs_f64())
        .filter(|&d| d >= 0.05);

    let mut cur = std::collections::HashMap::with_capacity(
        prev.as_ref().map_or(256, |(_, m)| m.len() + 16),
    );
    let mut count = 0usize;
    let mut best_live: Option<(f64, String)> = None;
    let mut best_total: Option<(u64, String)> = None;

    for entry in rd.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        let Some(st) = crate::provider::processes::read_stat(pid) else {
            continue;
        };
        // Exclude kthreadd (PID 2) and kernel worker threads, matching `ProcessesProvider`.
        if pid == 2 || st.ppid == 2 {
            continue;
        }
        count += 1;
        let key = (pid, st.start);
        if let (Some(dt), Some((_, old_map))) = (dt, prev.as_ref())
            && let Some(&old_ticks) = old_map.get(&key)
        {
            let pct = (st.ticks.saturating_sub(old_ticks) as f64 / tck / dt) * 100.0;
            if best_live.as_ref().is_none_or(|(bp, _)| pct > *bp) {
                best_live = Some((pct, st.comm.clone()));
            }
        } else if dt.is_none()
            && best_total.as_ref().is_none_or(|(bt, _)| st.ticks > *bt)
        {
            best_total = Some((st.ticks, st.comm.clone()));
        }
        cur.insert(key, st.ticks);
    }

    let top = if let Some((pct, name)) = best_live {
        Some(format!("{name} {pct:.1}%"))
    } else {
        best_total.map(|(_, name)| format!("{name} …"))
    };
    *prev = Some((now, cur));
    (Some(count), top)
}

#[cfg(target_os = "macos")]
fn sample_processes_fast(_prev: &mut Option<ProcSample>) -> (Option<usize>, Option<String>) {
    let mut cmd = Command::new("ps");
    cmd.args(["-Ao", "pcpu=,comm=", "-r"]);
    let Ok(out) = caps::output_within(&mut cmd, Duration::from_millis(800)) else {
        return (None, None);
    };
    if !out.status.success() {
        return (None, None);
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut count = 0usize;
    let mut top: Option<String> = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        count += 1;
        if top.is_none()
            && let Some((pct, name)) = trimmed.split_once(char::is_whitespace)
        {
            let name = name.trim();
            let base = name.rsplit('/').next().unwrap_or(name);
            top = Some(format!("{base} {}%", pct.trim()));
        }
    }
    (Some(count), top)
}

fn statfs_space(dir: &Path) -> Option<(u64, u64)> {
    let c = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes()).ok()?;
    let mut s: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c.as_ptr(), &mut s) } != 0 {
        return None;
    }
    let bsize = s.f_bsize as u64;
    let free = (s.f_bavail as u64).saturating_mul(bsize);
    let total = (s.f_blocks as u64).saturating_mul(bsize);
    Some((free, total))
}

impl Provider for DashboardProvider {
    fn source(&self) -> Source {
        Source::Dashboard
    }

    fn title(&self) -> String {
        format!("Dashboard · {}", crate::provider::sanitize(&self.host))
    }

    fn columns(&self) -> Vec<Column> {
        vec![
            Column::new("Panel", Constraint::Length(18)),
            Column::new("State", Constraint::Length(9)),
            Column::new("Summary", Constraint::Min(20)),
        ]
    }

    fn items(&self) -> &[Item] {
        &self.items
    }

    fn dashboard_cards(&self) -> Option<&[DashCard]> {
        Some(&self.cards)
    }

    fn sync_dashboard(
        &mut self,
        caps: &crate::caps::Caps,
        config: &crate::config::Config,
        live: &DashLiveState,
    ) {
        self.sync_context(caps, config, &live.cwd);
        self.sync_live_state(live);
    }

    fn refresh(&mut self) -> Result<()> {
        if let Some(col) = &self.collector
            && let Ok(g) = col.snapshot.lock()
        {
            self.snapshot = g.clone();
        }
        self.rebuild_cards();
        Ok(())
    }

    fn refresh_every(&self) -> Option<Duration> {
        Some(Duration::from_secs(2))
    }

    fn status(&self, _idx: usize) -> String {
        "Arrows/Tab select · Enter/click opens panel · F5 refreshes · Ctrl+D/Esc returns".into()
    }

    fn activate(&mut self, _i: usize) -> Result<Nav> {
        Ok(Nav::Stay)
    }

    fn details(&self, i: usize) -> Vec<(String, String)> {
        let Some(card) = self.cards.get(i) else {
            return vec![("Dashboard".into(), "No card selected".into())];
        };
        let mut rows = vec![
            ("Panel".into(), card.title.to_string()),
            ("Status".into(), card.badge.clone()),
        ];
        const LABELS: [&str; 3] = ["Summary", "Detail", "Shortcuts"];
        for (idx, (line, _)) in card.lines.iter().enumerate() {
            let lbl = LABELS.get(idx).copied().unwrap_or("Info");
            rows.push((lbl.into(), line.clone()));
        }
        if let Some((idx, total)) = card.page
            && total > 1
        {
            rows.push(("Card page".into(), format!("{} of {total} (auto-rotates)", idx + 1)));
        }
        if let Some(why) = &card.unavailable_reason {
            rows.push(("Note".into(), why.clone()));
        }
        rows.push((
            "Open".into(),
            "Enter opens panel · Ctrl+D toggles Dashboard".into(),
        ));
        rows
    }

    fn action(&self, key: u8, _i: usize) -> Option<ActionDef> {
        match key {
            5 => Some(ActionDef::new("Refresh")),
            _ => None,
        }
    }

    fn perform(&mut self, key: u8, _i: usize, _ctx: &super::ActionCtx) -> Result<Outcome> {
        if key == 5 {
            if let Some(col) = &self.collector {
                col.trigger(true);
            }
            self.refresh()?;
            return Ok(Outcome::Done("Dashboard refreshed".into()));
        }
        Ok(Outcome::Done(String::new()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_populates_cards_and_alert_badges() {
        let mut p = DashboardProvider::new("testhost");
        let caps = Caps {
            sudo: Cap::Ok("ok".into()),
            systemd: Cap::Ok("ok".into()),
            docker: Cap::Ok("ok".into()),
            llm: Cap::Ok("ok".into()),
            k8s: Cap::Ok("ok".into()),
        };
        let cfg = Config::default();
        p.sync_dashboard(
            &caps,
            &cfg,
            &DashLiveState {
                cwd: PathBuf::from("/tmp"),
                llm_models_count: 4,
                llm_model_missing: false,
                llm_top_bench: Some(("gemma-4-31b".into(), 8, 8, Some(11.2))),
                jobs_active: 1,
                jobs_done: 3,
                jobs_running_label: Some("Copy iso (64%)".into()),
                last_search: Some(("timeout".into(), 12)),
            },
        );
        p.set_snapshot_for_test(DashSnapshot {
            cpu_pct: Some(25.0),
            load_1m: Some(1.42),
            mem_used: Some(16 * 1024 * 1024 * 1024),
            mem_total: Some(64 * 1024 * 1024 * 1024),
            gpu_pct: Some(12.0),
            gpu_temp: Some(41.0),
            gpu_vram: Some((4096, 24576)),
            proc_total: Some(210),
            top_proc: Some("llama-server 312%".into()),
            svc_active: Some(140),
            svc_failed: Some(2),
            ctr_running: Some(3),
            ctr_stopped: Some(1),
            k8s_ctx: Some("k3s-dev".into()),
            k8s_ready: Some(17),
            k8s_total: Some(18),
            k8s_unhealthy: Some(1),
            net_iface: Some("eth0".into()),
            net_rx_bps: Some(2048.0),
            net_tx_bps: Some(1024.0),
            net_ports: Some(9),
            cwd_free_bytes: Some(50 * 1024 * 1024 * 1024),
            cwd_total_bytes: Some(100 * 1024 * 1024 * 1024),
            app_count: Some(24),
        });

        let cards = p.dashboard_cards().unwrap();
        assert_eq!(cards.len(), 12);
        assert!(cards[0].lines[0].0.contains("CPU 25%"));
        assert!(cards[0].lines[1].0.contains("GPU 12%"));
        assert_eq!(cards[2].badge, "2!");
        assert_eq!(cards[2].badge_tone, DashTone::Bad);
        assert_eq!(cards[3].badge, "3 up");
        assert_eq!(cards[4].badge, "1!");
        assert_eq!(cards[4].badge_tone, DashTone::Bad);
        assert!(cards[5].lines[0].0.contains("eth0"));
        assert_eq!(cards[7].badge, "1 RUN");
        assert!(cards[9].lines[0].0.contains("last: timeout"));
        assert!(
            cards[10].lines[0]
                .0
                .contains(if cfg!(target_os = "macos") {
                    "24 installed apps"
                } else {
                    "24 desktop launchers"
                })
        );

        // Phase 0: Performance shows CPU + meter, Files shows disk + meter, Agent shows model.
        assert!(cards[0].meter.is_some());
        assert_eq!(cards[0].page, Some((0, 3)));
        assert!(cards[6].meter.is_some());

        // Phase 1: Performance rotates to GPU usage, Files rotates to bookmarks (no disk meter!), Agent rotates to top bench score!
        p.set_phase_for_test(1);
        let cards1 = p.dashboard_cards().unwrap();
        assert!(cards1[0].lines[0].0.contains("GPU 12%"));
        assert_eq!(cards1[0].page, Some((1, 3)));
        assert!(
            cards1[6].meter.is_none(),
            "Files bookmarks page must not render disk free meter"
        );
        assert!(cards1[8].lines[0].0.contains("8/8 gemma-4-31b"));

        // Phase 2: Performance rotates to RAM usage.
        p.set_phase_for_test(2);
        let cards2 = p.dashboard_cards().unwrap();
        assert!(cards2[0].lines[0].0.contains("RAM"));
        assert_eq!(cards2[0].page, Some((2, 3)));
    }

    #[test]
    fn dashboard_warns_missing_llm_model_singular_units_and_presample_gpu() {
        let mut p = DashboardProvider::new("testhost");
        // Before first fast sample arrives, GPU line says "GPU …", not "No GPU".
        p.set_phase_for_test(0);
        let pre = p.dashboard_cards().unwrap();
        assert_eq!(pre[0].lines[1].0, "GPU …");

        let caps = Caps {
            sudo: Cap::Ok("ok".into()),
            systemd: Cap::Ok("ok".into()),
            docker: Cap::Ok("ok".into()),
            llm: Cap::Ok("ok".into()),
            k8s: Cap::Ok("ok".into()),
        };
        let cfg = Config::default();
        p.sync_dashboard(
            &caps,
            &cfg,
            &DashLiveState {
                cwd: PathBuf::from("/tmp"),
                llm_models_count: 5,
                llm_model_missing: true,
                llm_top_bench: None,
                jobs_active: 0,
                jobs_done: 0,
                jobs_running_label: None,
                last_search: Some(("needle".into(), 1)),
            },
        );
        p.set_snapshot_for_test(DashSnapshot {
            mem_total: Some(16 * 1024 * 1024 * 1024),
            proc_total: Some(1),
            svc_active: Some(12),
            svc_failed: Some(1),
            net_ports: Some(1),
            app_count: Some(1),
            ..DashSnapshot::default()
        });
        let cards = p.dashboard_cards().unwrap();
        // Sampled with no GPU present -> "No GPU".
        assert_eq!(cards[0].lines[1].0, "No GPU");
        // Singular grammar across cards.
        assert_eq!(cards[1].lines[0].0, "1 process");
        assert_eq!(cards[2].lines[0].0, "12 running");
        assert_eq!(cards[2].lines[1].0, "1 failed unit");
        assert_eq!(cards[5].lines[1].0, "1 listening port");
        assert_eq!(cards[9].lines[1].0, "1 match");
        assert_eq!(
            cards[10].lines[0].0,
            if cfg!(target_os = "macos") {
                "1 installed app"
            } else {
                "1 desktop launcher"
            }
        );
        // Configured LLM model absent from live server -> MODEL? warning badge.
        assert_eq!(cards[8].badge, "MODEL?");
        assert_eq!(cards[8].badge_tone, DashTone::Warn);
        assert!(cards[8].lines[1].0.contains("not on server (5 live)"));
    }

    #[test]
    fn collect_fast_samples_host_without_panicking() {
        let mut prev_cpu = None;
        let mut prev_net = None;
        let mut prev_procs = None;
        let snap = collect_fast(&mut prev_cpu, &mut prev_net, &mut prev_procs, Path::new("/"));
        let mem_total = snap.mem_total.expect("mem_total must be populated");
        let mem_used = snap.mem_used.expect("mem_used must be populated");
        // Must be in bytes (not MiB), and used must never exceed total.
        assert!(
            mem_total >= 128 * 1024 * 1024,
            "mem_total looks too small to be bytes: {mem_total}"
        );
        assert!(
            mem_used <= mem_total,
            "mem_used ({mem_used}) exceeded mem_total ({mem_total})"
        );
        assert!(snap.load_1m.is_some(), "load_1m should be populated");
        assert!(snap.net_ports.is_some(), "net_ports should be populated");
        assert!(prev_cpu.is_some(), "prev_cpu should be seeded");
        assert!(snap.cwd_total_bytes.is_some());
    }

    #[test]
    fn macos_net_counters_prefers_en_and_skips_loopback() {
        let netstat = "\
Name  Mtu   Network       Address            Ipkts Ierrs     Ibytes    Opkts Oerrs     Obytes  Coll
lo0   16384 <Link#1>                        100000     0   50000000   100000     0   50000000     0
gif0* 1280  <Link#2>                             0     0          0        0     0          0     0
utun0 1380  <Link#10>                           10     0       1024       10     0       2048     0
en0   1500  <Link#6>      aa:bb:cc:dd:ee:ff    500     0    1000000      400     0     500000     0
";
        let rows = macos_net_counters_from_netstat(netstat);
        assert!(!rows.iter().any(|(n, _, _)| n == "lo0"));
        assert_eq!(rows[0].0, "en0");
        assert_eq!(rows[0].1, 1_000_000);
        assert_eq!(rows[0].2, 500_000);

        let mut prev = None;
        let mut snap = DashSnapshot::default();
        apply_net_sample(&mut prev, rows, &mut snap);
        assert_eq!(snap.net_iface.as_deref(), Some("en0"));
    }
}
