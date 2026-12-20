//! Durable background jobs: detached self-spawned worker processes (`rusty-commander --run-job`)
//! that survive quitting the TUI, closing the terminal, or losing an SSH connection.
//!
//! State lives as atomic JSON files under `$XDG_STATE_HOME/rusty-commander/jobs/<id>.json`
//! (default `~/.local/state/rusty-commander/jobs/`), with optional `<id>.log` for shell jobs and
//! `<id>.cancel` flag files for clean cancellation.

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::jobs::{JobCtx, human_bytes};
use crate::provider::files::{copy_into_place_part_checked, measure};
use crate::provider::sanitize;

static WORKER_SIGTERM: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_worker_sigterm(_sig: libc::c_int) {
    WORKER_SIGTERM.store(true, Ordering::SeqCst);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DurableStatus {
    Queued,
    Running,
    Done,
    Failed,
    Cancelled,
}

impl DurableStatus {
    pub fn is_active(self) -> bool {
        matches!(self, Self::Queued | Self::Running)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DurableSpec {
    Copy {
        pairs: Vec<(PathBuf, PathBuf)>,
        #[serde(default)]
        overwrite: bool,
    },
    Move {
        pairs: Vec<(PathBuf, PathBuf)>,
        #[serde(default)]
        overwrite: bool,
    },
    Delete {
        roots: Vec<PathBuf>,
        expected_items: u64,
    },
    Shell {
        cmd: String,
        cwd: PathBuf,
    },
}

impl DurableSpec {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Copy { .. } => "copy",
            Self::Move { .. } => "move",
            Self::Delete { .. } => "delete",
            Self::Shell { .. } => "shell",
        }
    }

    pub fn unit(&self) -> &'static str {
        match self {
            Self::Copy { .. } | Self::Move { .. } => "bytes",
            Self::Delete { .. } => "items",
            Self::Shell { .. } => "lines",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DurableJob {
    pub id: String,
    pub label: String,
    pub kind: String,
    pub status: DurableStatus,
    pub pid: Option<u32>,
    /// `/proc/<pid>/stat` starttime ticks so cancel/reconcile never hits a reused PID.
    #[serde(default)]
    pub pid_start: Option<String>,
    pub done: u64,
    pub total: Option<u64>,
    pub unit: String,
    pub rate_bps: Option<f64>,
    pub started_epoch: u64,
    pub updated_epoch: u64,
    pub finished_epoch: Option<u64>,
    pub verdict: String,
    pub spec: DurableSpec,
    pub log_path: Option<PathBuf>,
}

impl DurableJob {
    pub fn fraction(&self) -> Option<f64> {
        let tot = self.total.filter(|&t| t > 0)?;
        Some((self.done as f64 / tot as f64).clamp(0.0, 1.0))
    }

    pub fn elapsed_secs(&self) -> u64 {
        let end = self.finished_epoch.unwrap_or_else(now_epoch);
        end.saturating_sub(self.started_epoch)
    }

    pub fn eta(&self) -> Option<Duration> {
        if !self.status.is_active() {
            return None;
        }
        let tot = self.total?;
        if self.done == 0 || self.done >= tot {
            return None;
        }
        let rate = self.rate_bps.filter(|&r| r > 0.0).or_else(|| {
            let el = self.elapsed_secs() as f64;
            (el >= 1.0).then(|| self.done as f64 / el)
        })?;
        Some(Duration::from_secs_f64((tot - self.done) as f64 / rate))
    }

    pub fn progress_summary(&self) -> String {
        if self.unit == "bytes" {
            if let Some(tot) = self.total.filter(|&t| t > 0) {
                let pct = ((self.done as f64 / tot as f64) * 100.0).clamp(0.0, 100.0);
                let mut s = format!("{pct:.0}% · {} / {}", human_bytes(self.done), human_bytes(tot));
                if let Some(r) = self.rate_bps.filter(|&r| r > 0.0) {
                    s.push_str(&format!(" · {}/s", human_bytes(r as u64)));
                }
                if let Some(eta) = self.eta() {
                    s.push_str(&format!(" · {} left", crate::jobs::human_duration(eta)));
                }
                return s;
            }
            if self.done > 0 {
                return human_bytes(self.done);
            }
        } else if self.unit == "items" {
            if let Some(tot) = self.total.filter(|&t| t > 0) {
                let pct = ((self.done as f64 / tot as f64) * 100.0).clamp(0.0, 100.0);
                return format!("{pct:.0}% · {} / {} items", self.done, tot);
            }
        } else if self.unit == "lines" && self.done > 0 {
            return format!("{} lines · {}", self.done, crate::jobs::human_duration(Duration::from_secs(self.elapsed_secs())));
        }
        crate::jobs::human_duration(Duration::from_secs(self.elapsed_secs()))
    }
}

pub fn now_epoch() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// `$XDG_STATE_HOME/rusty-commander/jobs` (default `~/.local/state/rusty-commander/jobs`).
pub fn default_dir() -> PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| "/".into())
                .join(".local/state")
        });
    base.join("rusty-commander").join("jobs")
}

/// Strictly validate a durable job ID (`[A-Za-z0-9_-]`, 1..=64 bytes) so crafted JSON
/// cannot escape the jobs state directory via `../` path traversal.
pub fn valid_job_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn job_json_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.json"))
}

fn job_cancel_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.cancel"))
}

fn job_log_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.log"))
}

fn make_job_id() -> String {
    let ts = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let pid = std::process::id();
    format!("{ts}-{:04x}", (nanos ^ pid) & 0xffff)
}

pub fn save_atomic(path: &Path, job: &DurableJob) -> Result<()> {
    if !valid_job_id(&job.id) {
        bail!("invalid durable job id");
    }
    let parent = path.parent().unwrap_or(Path::new("."));
    crate::audit::ensure_private_dir(parent, false)
        .with_context(|| format!("create {}", parent.display()))?;
    let data = serde_json::to_vec_pretty(job)?;
    let (tmp, mut f) = crate::audit::create_private_file(parent, ".job", ".tmp")
        .with_context(|| format!("create temp in {}", parent.display()))?;
    if let Err(e) = f.write_all(&data) {
        let _ = fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("write {}", tmp.display()));
    }
    drop(f);
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("replace {}", path.display()));
    }
    Ok(())
}

pub fn load_job(path: &Path) -> Result<DurableJob> {
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    const MAX_JOB_JSON_BYTES: u64 = 1024 * 1024;
    let f = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .with_context(|| format!("open {}", path.display()))?;
    let meta = f
        .metadata()
        .with_context(|| format!("stat {}", path.display()))?;
    if !meta.file_type().is_file() {
        bail!("refusing non-regular durable job file {}", path.display());
    }
    // SAFETY: geteuid has no preconditions and cannot fail.
    let euid = unsafe { libc::geteuid() };
    if meta.uid() != euid {
        bail!(
            "refusing durable job file {} owned by uid {} (expected {euid})",
            path.display(),
            meta.uid()
        );
    }
    let mut raw = String::new();
    f.take(MAX_JOB_JSON_BYTES + 1)
        .read_to_string(&mut raw)
        .with_context(|| format!("read {}", path.display()))?;
    if raw.len() as u64 > MAX_JOB_JSON_BYTES {
        bail!("durable job file {} exceeds 1 MiB limit", path.display());
    }
    let mut job: DurableJob =
        serde_json::from_str(&raw).with_context(|| format!("parse {}", path.display()))?;
    if !valid_job_id(&job.id) {
        bail!("refusing durable job with unsafe id `{}`", sanitize(&job.id));
    }
    // Always derive the log path deterministically from `(state_dir, job.id)` — never trust
    // an arbitrary `log_path` written into the JSON file.
    if matches!(job.spec, DurableSpec::Shell { .. }) {
        let dir = path.parent().unwrap_or(Path::new("."));
        job.log_path = Some(job_log_path(dir, &job.id));
    } else {
        job.log_path = None;
    }
    Ok(job)
}

/// Read a process start-time token to uniquely identify a process instance across PID reuse.
/// Pins `LC_ALL=C` and `TZ=UTC0` so the token never varies across SSH/GUI locales or time zones.
#[cfg(target_os = "macos")]
fn read_pid_start_time(pid: u32) -> Option<String> {
    let mut cmd = Command::new("/bin/ps");
    cmd.env("LC_ALL", "C")
        .env("TZ", "UTC0")
        .args(["-p", &pid.to_string(), "-o", "lstart="]);
    let out = crate::caps::output_within(&mut cmd, Duration::from_secs(2)).ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    (!s.is_empty()).then_some(s)
}

/// Read `/proc/<pid>/stat` start-time ticks (field 22) to uniquely identify a process instance.
#[cfg(not(target_os = "macos"))]
fn read_pid_start_time(pid: u32) -> Option<String> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let close = stat.rfind(')')?;
    stat[close + 2..].split_whitespace().nth(19).map(str::to_string)
}

fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    // SAFETY: kill(pid, 0) only probes whether the process exists.
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Verify that `pid` is alive AND still belongs to the same process start time (when recorded).
fn pid_matches(pid: u32, expected_start: Option<&str>) -> bool {
    if !pid_alive(pid) {
        return false;
    }
    match expected_start {
        Some(want) => read_pid_start_time(pid).is_some_and(|live| live == want),
        None => true,
    }
}

/// List all durable jobs in `dir`, reconciling any dead workers, sorted active-first then newest.
pub fn list_jobs(dir: &Path) -> Vec<DurableJob> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let now = now_epoch();
    for ent in rd.flatten() {
        let p = ent.path();
        if p.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(mut job) = load_job(&p) else {
            continue;
        };
        // Reconcile orphaned workers (e.g. SIGKILL / OOM / reboot) after a brief startup grace window.
        if job.status.is_active() {
            let dead = match job.pid {
                Some(pid) => !pid_matches(pid, job.pid_start.as_deref()),
                None => now.saturating_sub(job.started_epoch) > 10,
            };
            if dead {
                job.status = DurableStatus::Failed;
                job.finished_epoch = Some(now);
                job.updated_epoch = now;
                if job.verdict.is_empty() {
                    job.verdict = "Worker process stopped unexpectedly".into();
                }
                let _ = save_atomic(&p, &job);
            }
        }
        out.push(job);
    }
    out.sort_by(|a, b| {
        b.status
            .is_active()
            .cmp(&a.status.is_active())
            .then_with(|| b.started_epoch.cmp(&a.started_epoch))
            .then_with(|| b.id.cmp(&a.id))
    });
    out
}

/// Spawn a fully detached durable worker (`setsid`) that survives closing Rusty or SSH disconnect.
pub fn spawn_detached(dir: &Path, label: impl Into<String>, spec: DurableSpec) -> Result<DurableJob> {
    crate::audit::ensure_private_dir(dir, false)
        .with_context(|| format!("create {}", dir.display()))?;
    let id = make_job_id();
    let now = now_epoch();
    let log_path = matches!(spec, DurableSpec::Shell { .. }).then(|| job_log_path(dir, &id));
    let mut job = DurableJob {
        id: id.clone(),
        label: sanitize(&label.into()),
        kind: spec.kind().into(),
        status: DurableStatus::Queued,
        pid: None,
        pid_start: None,
        done: 0,
        total: match &spec {
            DurableSpec::Delete { expected_items, .. } if *expected_items > 0 => {
                Some(*expected_items)
            }
            _ => None,
        },
        unit: spec.unit().into(),
        rate_bps: None,
        started_epoch: now,
        updated_epoch: now,
        finished_epoch: None,
        verdict: String::new(),
        spec,
        log_path,
    };
    let json_path = job_json_path(dir, &id);
    save_atomic(&json_path, &job)?;

    let exe = std::env::current_exe().context("resolve current executable")?;
    let mut cmd = Command::new(exe);
    cmd.arg("--run-job")
        .arg(&json_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: setsid() is async-signal-safe and detaches the worker into its own session so
    // closing the TUI, terminal emulator, or SSH session never sends SIGHUP to the job.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let child = cmd.spawn().context("spawn durable job worker")?;
    let child_pid = child.id();
    // Do NOT overwrite the on-disk JSON a second time here: the detached worker writes
    // `Running` (and its own `pid` + `pid_start`) immediately on startup, so a late parent
    // rewrite could clobber a fast worker's terminal `Done` record with a stale `Queued` copy.
    job.pid = Some(child_pid);
    job.pid_start = read_pid_start_time(child_pid);
    Ok(job)
}

/// Request clean cancellation of a running durable job.
pub fn cancel_job(dir: &Path, id: &str) -> Result<String> {
    if !valid_job_id(id) {
        bail!("invalid durable job id");
    }
    let json_path = job_json_path(dir, id);
    let job = load_job(&json_path)?;
    if !job.status.is_active() {
        bail!("{} is already {}", job.label, job.status.label());
    }
    let cancel_path = job_cancel_path(dir, id);
    {
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        if let Ok(mut f) = opts.open(&cancel_path) {
            let _ = f.write_all(b"cancel\n");
        }
    }
    if let Some(pid) = job.pid
        && pid_matches(pid, job.pid_start.as_deref())
    {
        // SAFETY: SIGTERM asks the verified worker PID (matching recorded start time) to stop cleanly.
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGTERM);
        }
    }
    Ok(format!("Cancelling durable job: {}", job.label))
}

/// Remove a finished/cancelled/failed durable job record and its log from disk.
pub fn remove_job(dir: &Path, id: &str) -> Result<String> {
    if !valid_job_id(id) {
        bail!("invalid durable job id");
    }
    let json_path = job_json_path(dir, id);
    let job = load_job(&json_path)?;
    if job.status.is_active() {
        bail!("{} is still running; cancel it first", job.label);
    }
    let _ = fs::remove_file(&json_path);
    let _ = fs::remove_file(job_cancel_path(dir, id));
    let _ = fs::remove_file(job_log_path(dir, id));
    Ok(format!("Removed job record: {}", job.label))
}

/// Remove all finished/failed/cancelled durable jobs.
pub fn clear_finished(dir: &Path) -> usize {
    let mut removed = 0;
    for job in list_jobs(dir) {
        if !job.status.is_active() && valid_job_id(&job.id) {
            let _ = fs::remove_file(job_json_path(dir, &job.id));
            let _ = fs::remove_file(job_cancel_path(dir, &job.id));
            let _ = fs::remove_file(job_log_path(dir, &job.id));
            removed += 1;
        }
    }
    removed
}

/// Tail the last `max_lines` of a durable job's log (if any).
/// Opens with `O_NOFOLLOW | O_NONBLOCK` and verifies `is_file()` so a symlinked or special log
/// path inside the state directory can never disclose an arbitrary file or block the TUI/MCP server.
pub fn tail_log(job: &DurableJob, max_lines: usize) -> Vec<String> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;

    const MAX_LOG_READ_BYTES: u64 = 2 * 1024 * 1024;
    let Some(p) = &job.log_path else {
        return Vec::new();
    };
    let Ok(f) = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(p)
    else {
        return Vec::new();
    };
    let Ok(meta) = f.metadata() else {
        return Vec::new();
    };
    if !meta.file_type().is_file() {
        return Vec::new();
    }
    let mut buf = Vec::new();
    if f.take(MAX_LOG_READ_BYTES).read_to_end(&mut buf).is_err() {
        return Vec::new();
    }
    let raw = String::from_utf8_lossy(&buf);
    let lines: Vec<String> = raw.lines().map(sanitize).collect();
    if lines.len() <= max_lines {
        lines
    } else {
        lines[lines.len() - max_lines..].to_vec()
    }
}

/// Execute the durable job described by `json_path` (called by `rusty-commander --run-job <path>`).
pub fn run_worker(json_path: &Path) -> Result<()> {
    // Ignore SIGHUP (SSH disconnect) and catch SIGTERM for clean cancellation + partial cleanup.
    // SAFETY: standard POSIX signal registration with async-signal-safe handler.
    unsafe {
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
        libc::signal(
            libc::SIGTERM,
            handle_worker_sigterm as *const () as libc::sighandler_t,
        );
    }

    let dir = json_path.parent().unwrap_or(Path::new(".")).to_path_buf();
    let mut job = load_job(json_path)?;
    let cancel_file = job_cancel_path(&dir, &job.id);
    let my_pid = std::process::id();
    job.status = DurableStatus::Running;
    job.pid = Some(my_pid);
    job.pid_start = read_pid_start_time(my_pid);
    job.updated_epoch = now_epoch();
    save_atomic(json_path, &job)?;

    let cancel = Arc::new(AtomicBool::new(
        cancel_file.exists() || WORKER_SIGTERM.load(Ordering::Relaxed),
    ));
    let (ptx, prx) = mpsc::channel::<(u64, Option<u64>)>();

    // Background watcher thread: syncs SIGTERM / `.cancel` file into `cancel` and persists
    // throttled progress snapshots to `json_path` every ~250 ms.
    let done_flag = Arc::new(AtomicBool::new(false));
    let watcher_done = done_flag.clone();
    let watcher_cancel = cancel.clone();
    let watcher_cancel_file = cancel_file.clone();
    let watcher_json_path = json_path.to_path_buf();
    let mut watcher_job = job.clone();
    let started_inst = Instant::now();

    let watcher = std::thread::spawn(move || {
        let mut last_write = Instant::now();
        let mut dirty = false;
        while !watcher_done.load(Ordering::Acquire) {
            if WORKER_SIGTERM.load(Ordering::Relaxed) || watcher_cancel_file.exists() {
                watcher_cancel.store(true, Ordering::Relaxed);
            }
            while let Ok((d, t)) = prx.try_recv() {
                watcher_job.done = d;
                if t.is_some() {
                    watcher_job.total = t;
                }
                let el = started_inst.elapsed().as_secs_f64();
                if el >= 0.4 && d > 0 {
                    watcher_job.rate_bps = Some(d as f64 / el);
                }
                dirty = true;
            }
            if dirty && last_write.elapsed() >= Duration::from_millis(250) {
                watcher_job.updated_epoch = now_epoch();
                let _ = save_atomic(&watcher_json_path, &watcher_job);
                last_write = Instant::now();
                dirty = false;
            }
            std::thread::sleep(Duration::from_millis(80));
        }
        // Drain any final progress update before returning the latest counts.
        while let Ok((d, t)) = prx.try_recv() {
            watcher_job.done = d;
            if t.is_some() {
                watcher_job.total = t;
            }
        }
        watcher_job
    });

    let ctx = JobCtx::for_worker(cancel.clone(), ptx);
    let outcome = execute_spec(&job, &ctx);

    done_flag.store(true, Ordering::Release);
    if let Ok(latest) = watcher.join() {
        job.done = latest.done;
        job.total = latest.total;
        job.rate_bps = latest.rate_bps;
    }

    let finished = now_epoch();
    job.updated_epoch = finished;
    job.finished_epoch = Some(finished);
    match outcome {
        Ok(verdict) => {
            job.status = DurableStatus::Done;
            if let Some(tot) = job.total {
                job.done = job.done.max(tot);
            }
            job.verdict = sanitize(&verdict);
        }
        Err(e) => {
            let cancelled = cancel.load(Ordering::Relaxed)
                || WORKER_SIGTERM.load(Ordering::Relaxed)
                || format!("{e:#}").to_lowercase().contains("cancelled");
            job.status = if cancelled {
                DurableStatus::Cancelled
            } else {
                DurableStatus::Failed
            };
            job.verdict = sanitize(&format!("{e:#}"));
        }
    }
    let _ = fs::remove_file(&cancel_file);
    save_atomic(json_path, &job)?;
    Ok(())
}

fn execute_spec(job: &DurableJob, ctx: &JobCtx) -> Result<String> {
    let started = Instant::now();
    match &job.spec {
        DurableSpec::Copy { pairs, overwrite } => {
            let mut grand = 0u64;
            for (src, _) in pairs {
                grand += measure(src, ctx)?;
            }
            ctx.progress(0, Some(grand));
            let mut moved = 0u64;
            for (src, dst) in pairs {
                ctx.check()?;
                moved += copy_into_place_part_checked(src, dst, ctx, moved, Some(grand), *overwrite)?;
            }
            let elapsed = started.elapsed().as_secs_f64();
            let rate = if elapsed >= 0.5 && moved > 0 {
                format!(" ({}/s)", human_bytes((moved as f64 / elapsed) as u64))
            } else {
                String::new()
            };
            if pairs.len() == 1 {
                Ok(format!(
                    "Copied {} → {} ({}){rate}",
                    sanitize(&pairs[0].0.file_name().unwrap_or_default().to_string_lossy()),
                    sanitize(&pairs[0].1.display().to_string()),
                    human_bytes(moved)
                ))
            } else {
                Ok(format!(
                    "Copied {} items ({}){rate}",
                    pairs.len(),
                    human_bytes(moved)
                ))
            }
        }
        DurableSpec::Move { pairs, overwrite } => {
            // Try instant same-filesystem rename first; only measure and copy EXDEV pairs.
            let mut cross_fs: Vec<(&PathBuf, &PathBuf)> = Vec::new();
            for (src, dst) in pairs {
                ctx.check()?;
                if !*overwrite && fs::symlink_metadata(dst).is_ok() {
                    bail!("move {} → {}: destination already exists", src.display(), dst.display());
                }
                let ren_res = if *overwrite {
                    fs::rename(src, dst)
                } else {
                    let is_dir = fs::symlink_metadata(src)
                        .map(|m| m.is_dir() && !m.file_type().is_symlink())
                        .unwrap_or(false);
                    if is_dir {
                        fs::rename(src, dst)
                    } else {
                        // Atomic no-overwrite move on same filesystem: fails with EEXIST if `dst` appeared.
                        fs::hard_link(src, dst).and_then(|()| fs::remove_file(src))
                    }
                };
                match ren_res {
                    Ok(()) => {}
                    Err(err) if err.raw_os_error() == Some(libc::EXDEV) => cross_fs.push((src, dst)),
                    Err(err) => {
                        return Err(err)
                            .with_context(|| format!("move {} → {}", src.display(), dst.display()));
                    }
                }
            }
            let mut moved = 0u64;
            if !cross_fs.is_empty() {
                let mut grand = 0u64;
                for (src, _) in &cross_fs {
                    grand += measure(src, ctx)?;
                }
                ctx.progress(0, Some(grand));
                for (src, dst) in &cross_fs {
                    ctx.check()?;
                    let is_dir = fs::symlink_metadata(src)
                        .map(|m| m.is_dir() && !m.file_type().is_symlink())
                        .unwrap_or(false);
                    moved +=
                        copy_into_place_part_checked(src, dst, ctx, moved, Some(grand), *overwrite)?;
                    if is_dir {
                        fs::remove_dir_all(src)
                            .with_context(|| format!("remove original {}", src.display()))?;
                    } else {
                        fs::remove_file(src)
                            .with_context(|| format!("remove original {}", src.display()))?;
                    }
                }
            }
            let elapsed = started.elapsed().as_secs_f64();
            let rate = if elapsed >= 0.5 && moved > 0 {
                format!(" ({}/s)", human_bytes((moved as f64 / elapsed) as u64))
            } else {
                String::new()
            };
            if pairs.len() == 1 {
                if moved > 0 {
                    Ok(format!(
                        "Moved {} → {} ({}){rate}",
                        sanitize(&pairs[0].0.file_name().unwrap_or_default().to_string_lossy()),
                        sanitize(&pairs[0].1.display().to_string()),
                        human_bytes(moved)
                    ))
                } else {
                    Ok(format!(
                        "Moved {} → {}",
                        sanitize(&pairs[0].0.file_name().unwrap_or_default().to_string_lossy()),
                        sanitize(&pairs[0].1.display().to_string())
                    ))
                }
            } else if moved > 0 {
                Ok(format!(
                    "Moved {} items ({}){rate}",
                    pairs.len(),
                    human_bytes(moved)
                ))
            } else {
                Ok(format!("Moved {} items", pairs.len()))
            }
        }
        DurableSpec::Delete {
            roots,
            expected_items,
        } => {
            let plan = crate::rmtree::Plan {
                side: 0,
                keys: Vec::new(),
                roots: roots.clone(),
                cost: crate::rmtree::Cost {
                    files: *expected_items,
                    ..Default::default()
                },
            };
            crate::rmtree::delete(&plan, ctx)
        }
        DurableSpec::Shell { cmd, cwd } => execute_shell_job(cmd, cwd, job.log_path.as_deref(), ctx),
    }
}

fn execute_shell_job(
    cmd: &str,
    cwd: &Path,
    log_path: Option<&Path>,
    ctx: &JobCtx,
) -> Result<String> {
    let mut c = Command::new("/bin/sh");
    c.arg("-c")
        .arg(cmd)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Put the shell command in its own process group so cancelling kills pipelines cleanly.
    // SAFETY: setpgid(0, 0) is async-signal-safe.
    unsafe {
        c.pre_exec(|| {
            libc::setpgid(0, 0);
            Ok(())
        });
    }
    let mut child = c.spawn().with_context(|| format!("spawn `{cmd}`"))?;
    let child_pid = child.id() as libc::pid_t;

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let (ltx, lrx) = mpsc::channel::<String>();

    let spawn_reader = |stream: Box<dyn std::io::Read + Send>, tx: mpsc::Sender<String>| {
        std::thread::spawn(move || {
            let reader = BufReader::new(stream);
            for line in reader.lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        })
    };
    let t_out = stdout.map(|s| spawn_reader(Box::new(s), ltx.clone()));
    let t_err = stderr.map(|s| spawn_reader(Box::new(s), ltx.clone()));
    drop(ltx);

    let mut log_file = log_path.and_then(|p| {
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        opts.open(p).ok()
    });
    let mut lines_count = 0u64;
    let mut last_line = String::new();

    loop {
        while let Ok(line) = lrx.try_recv() {
            lines_count += 1;
            if let Some(f) = log_file.as_mut() {
                let _ = writeln!(f, "{line}");
            }
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                last_line = sanitize(trimmed);
            }
            ctx.progress(lines_count, None);
        }
        if ctx.cancelled() {
            // SAFETY: negative pid kills the child's process group cleanly.
            unsafe {
                libc::kill(-child_pid, libc::SIGTERM);
            }
            std::thread::sleep(Duration::from_millis(200));
            let _ = child.kill();
            let _ = child.wait();
            if let Some(t) = t_out {
                let _ = t.join();
            }
            if let Some(t) = t_err {
                let _ = t.join();
            }
            bail!("cancelled");
        }
        match child.try_wait()? {
            Some(status) => {
                if let Some(t) = t_out {
                    let _ = t.join();
                }
                if let Some(t) = t_err {
                    let _ = t.join();
                }
                while let Ok(line) = lrx.try_recv() {
                    lines_count += 1;
                    if let Some(f) = log_file.as_mut() {
                        let _ = writeln!(f, "{line}");
                    }
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        last_line = sanitize(trimmed);
                    }
                }
                ctx.progress(lines_count, None);
                if status.success() {
                    return Ok(if last_line.is_empty() {
                        format!("Finished `{}` (exit 0)", sanitize(cmd))
                    } else {
                        format!("Finished `{}`: {last_line}", sanitize(cmd))
                    });
                }
                let code = status.code().unwrap_or(-1);
                if last_line.is_empty() {
                    bail!("`{}` exited with status {code}", sanitize(cmd));
                }
                bail!("`{}` exited {code}: {last_line}", sanitize(cmd));
            }
            None => std::thread::sleep(Duration::from_millis(60)),
        }
    }
}

/// Polls durable jobs on disk so the TUI headline bar stays live and panels refresh when a job lands.
pub struct DurableMonitor {
    dir: PathBuf,
    enabled: bool,
    last_poll: Option<Instant>,
    seen: HashMap<String, DurableStatus>,
    finished_count: usize,
    pub running: Vec<DurableJob>,
}

impl DurableMonitor {
    pub fn new(dir: PathBuf, enabled: bool) -> Self {
        let mut m = Self {
            dir,
            enabled,
            last_poll: None,
            seen: HashMap::new(),
            finished_count: 0,
            running: Vec::new(),
        };
        if enabled {
            // Seed `seen` on startup so old finished jobs don't spam verdicts, while still
            // tracking any currently active jobs that survived a previous session!
            let all = list_jobs(&m.dir);
            for j in &all {
                m.seen.insert(j.id.clone(), j.status);
            }
            let active: Vec<DurableJob> = all.into_iter().filter(|j| j.status.is_active()).collect();
            m.finished_count = m.seen.len().saturating_sub(active.len());
            m.running = active;
            m.last_poll = Some(Instant::now());
        }
        m
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Return `(active_count, finished_count, top_running_summary)` directly from memory (zero disk I/O).
    pub fn summary(&self) -> (usize, usize, Option<String>) {
        let active = self.running.len();
        let top = self
            .running
            .first()
            .map(|j| format!("{} ({})", j.label, j.progress_summary()));
        (active, self.finished_count, top)
    }

    pub fn note_spawned(&mut self, job: DurableJob) {
        self.seen.insert(job.id.clone(), job.status);
        self.running.insert(0, job);
        self.last_poll = None;
    }

    /// Poll at most every 400 ms. Returns `(verdict_text, is_error)` for any job that just finished.
    pub fn poll(&mut self) -> Vec<(String, bool)> {
        if !self.enabled {
            return Vec::new();
        }
        if self
            .last_poll
            .is_some_and(|t| t.elapsed() < Duration::from_millis(400))
        {
            return Vec::new();
        }
        self.last_poll = Some(Instant::now());
        let all = list_jobs(&self.dir);
        let total_on_disk = all.len();
        let mut on_disk_ids = std::collections::HashSet::with_capacity(total_on_disk);
        let mut landed = Vec::new();
        let mut active = Vec::new();

        for job in all {
            on_disk_ids.insert(job.id.clone());
            let prev = self.seen.insert(job.id.clone(), job.status);
            if job.status.is_active() {
                active.push(job);
            } else if prev.is_some_and(DurableStatus::is_active) {
                let is_err = matches!(job.status, DurableStatus::Failed | DurableStatus::Cancelled);
                let msg = if job.verdict.is_empty() {
                    format!("{}: {}", job.label, job.status.label())
                } else {
                    job.verdict.clone()
                };
                landed.push((msg, is_err));
            }
        }
        self.seen.retain(|id, _| on_disk_ids.contains(id));
        self.finished_count = total_on_disk.saturating_sub(active.len());
        self.running = active;
        landed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_copies_file_and_writes_verdict() {
        let dir = tempfile::tempdir().unwrap();
        let jobs_dir = dir.path().join("jobs");
        let src = dir.path().join("big.bin");
        let dst = dir.path().join("copied.bin");
        fs::write(&src, vec![42u8; 2 << 20]).unwrap();

        let job = DurableJob {
            id: "test-copy-1".into(),
            label: "Copy big.bin".into(),
            kind: "copy".into(),
            status: DurableStatus::Queued,
            pid: None,
            pid_start: None,
            done: 0,
            total: None,
            unit: "bytes".into(),
            rate_bps: None,
            started_epoch: now_epoch(),
            updated_epoch: now_epoch(),
            finished_epoch: None,
            verdict: String::new(),
            spec: DurableSpec::Copy {
                pairs: vec![(src.clone(), dst.clone())],
                overwrite: false,
            },
            log_path: None,
        };
        let jp = job_json_path(&jobs_dir, &job.id);
        save_atomic(&jp, &job).unwrap();

        run_worker(&jp).unwrap();

        let after = load_job(&jp).unwrap();
        assert_eq!(after.status, DurableStatus::Done);
        assert_eq!(after.done, 2 << 20);
        assert_eq!(after.total, Some(2 << 20));
        assert!(after.verdict.contains("Copied"), "{}", after.verdict);
        assert_eq!(fs::read(&dst).unwrap().len(), 2 << 20);
    }

    #[test]
    fn worker_runs_shell_command_and_captures_log() {
        let dir = tempfile::tempdir().unwrap();
        let jobs_dir = dir.path().join("jobs");
        let log = job_log_path(&jobs_dir, "test-sh-1");
        let job = DurableJob {
            id: "test-sh-1".into(),
            label: "bg: echo hello".into(),
            kind: "shell".into(),
            status: DurableStatus::Queued,
            pid: None,
            pid_start: None,
            done: 0,
            total: None,
            unit: "lines".into(),
            rate_bps: None,
            started_epoch: now_epoch(),
            updated_epoch: now_epoch(),
            finished_epoch: None,
            verdict: String::new(),
            spec: DurableSpec::Shell {
                cmd: "echo line1; echo hello durable".into(),
                cwd: dir.path().to_path_buf(),
            },
            log_path: Some(log),
        };
        let jp = job_json_path(&jobs_dir, &job.id);
        save_atomic(&jp, &job).unwrap();

        run_worker(&jp).unwrap();

        let after = load_job(&jp).unwrap();
        assert_eq!(after.status, DurableStatus::Done);
        assert!(after.verdict.contains("hello durable"), "{}", after.verdict);
        let tail = tail_log(&after, 10);
        assert_eq!(tail, vec!["line1", "hello durable"]);
    }

    #[test]
    fn cancel_marker_stops_copy_and_leaves_no_partial() {
        let dir = tempfile::tempdir().unwrap();
        let jobs_dir = dir.path().join("jobs");
        let src = dir.path().join("src.bin");
        let dst = dir.path().join("dst.bin");
        fs::write(&src, vec![7u8; 3 << 20]).unwrap();

        let job = DurableJob {
            id: "test-cancel-1".into(),
            label: "Copy src.bin".into(),
            kind: "copy".into(),
            status: DurableStatus::Queued,
            pid: None,
            pid_start: None,
            done: 0,
            total: None,
            unit: "bytes".into(),
            rate_bps: None,
            started_epoch: now_epoch(),
            updated_epoch: now_epoch(),
            finished_epoch: None,
            verdict: String::new(),
            spec: DurableSpec::Copy {
                pairs: vec![(src, dst.clone())],
                overwrite: false,
            },
            log_path: None,
        };
        let jp = job_json_path(&jobs_dir, &job.id);
        save_atomic(&jp, &job).unwrap();
        // Pre-create cancel marker so worker cancels cleanly on its first check.
        fs::write(job_cancel_path(&jobs_dir, &job.id), b"cancel\n").unwrap();

        run_worker(&jp).unwrap();

        let after = load_job(&jp).unwrap();
        assert_eq!(after.status, DurableStatus::Cancelled);
        assert!(!dst.exists(), "cancelled copy must not leave dst");
        assert!(
            !dir.path().join(".dst.bin.drax-partial").exists(),
            "partial file must be cleaned up"
        );
    }

    #[test]
    fn list_jobs_marks_dead_worker_pid_as_failed() {
        let dir = tempfile::tempdir().unwrap();
        let job = DurableJob {
            id: "orphan-1".into(),
            label: "Copy orphan".into(),
            kind: "copy".into(),
            status: DurableStatus::Running,
            pid: Some(999_999_991),
            pid_start: None,
            done: 100,
            total: Some(1000),
            unit: "bytes".into(),
            rate_bps: None,
            started_epoch: now_epoch().saturating_sub(30),
            updated_epoch: now_epoch().saturating_sub(30),
            finished_epoch: None,
            verdict: String::new(),
            spec: DurableSpec::Shell {
                cmd: "true".into(),
                cwd: dir.path().to_path_buf(),
            },
            log_path: None,
        };
        save_atomic(&job_json_path(dir.path(), &job.id), &job).unwrap();
        let jobs = list_jobs(dir.path());
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].status, DurableStatus::Failed);
        assert!(jobs[0].verdict.contains("unexpectedly"));
    }

    #[test]
    fn rejects_traversal_job_ids_and_derives_log_path_safely() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!valid_job_id("../../evil"));
        assert!(!valid_job_id("a/b"));
        assert!(!valid_job_id(""));
        assert!(valid_job_id("20261213-150000-abcd"));
        assert!(cancel_job(dir.path(), "../../evil").is_err());
        assert!(remove_job(dir.path(), "../outside").is_err());

        // Even if a JSON file specifies an arbitrary log_path outside state dir, load_job
        // overrides it with the derived `<state_dir>/<id>.log` path.
        let jp = job_json_path(dir.path(), "good-1");
        let crafted = serde_json::json!({
            "id": "good-1",
            "label": "bg: echo hi",
            "kind": "shell",
            "status": "queued",
            "pid": null,
            "done": 0,
            "total": null,
            "unit": "lines",
            "rate_bps": null,
            "started_epoch": 1,
            "updated_epoch": 1,
            "finished_epoch": null,
            "verdict": "",
            "spec": {"type": "shell", "cmd": "echo hi", "cwd": "/tmp"},
            "log_path": "/etc/passwd"
        });
        fs::write(&jp, serde_json::to_vec(&crafted).unwrap()).unwrap();
        let loaded = load_job(&jp).unwrap();
        assert_eq!(loaded.log_path, Some(job_log_path(dir.path(), "good-1")));

        // A symlinked `<id>.log` pointing outside the state dir must never be tailed.
        let secret = dir.path().join("secret.txt");
        fs::write(&secret, "TOP-SECRET-LINE\n").unwrap();
        std::os::unix::fs::symlink(&secret, job_log_path(dir.path(), "good-1")).unwrap();
        assert!(
            tail_log(&loaded, 20).is_empty(),
            "tail_log must refuse symlinks via O_NOFOLLOW"
        );

        // A symlinked job JSON must be refused by load_job via O_NOFOLLOW.
        let link_jp = dir.path().join("link-job.json");
        std::os::unix::fs::symlink(&jp, &link_jp).unwrap();
        assert!(
            load_job(&link_jp).is_err(),
            "load_job must refuse symlinks via O_NOFOLLOW"
        );
    }

    #[test]
    fn durable_copy_and_move_refuse_overwrite_when_flag_is_false() {
        let dir = tempfile::tempdir().unwrap();
        let jobs_dir = dir.path().join("jobs");
        let src = dir.path().join("src.txt");
        let dst = dir.path().join("dst.txt");
        fs::write(&src, "new-content").unwrap();
        fs::write(&dst, "precious-existing").unwrap();

        let job = DurableJob {
            id: "no-clobber-1".into(),
            label: "copy".into(),
            kind: "copy".into(),
            status: DurableStatus::Queued,
            pid: None,
            pid_start: None,
            done: 0,
            total: None,
            unit: "bytes".into(),
            rate_bps: None,
            started_epoch: now_epoch(),
            updated_epoch: now_epoch(),
            finished_epoch: None,
            verdict: String::new(),
            spec: DurableSpec::Copy {
                pairs: vec![(src.clone(), dst.clone())],
                overwrite: false,
            },
            log_path: None,
        };
        let jp = job_json_path(&jobs_dir, &job.id);
        save_atomic(&jp, &job).unwrap();
        run_worker(&jp).unwrap();
        let after = load_job(&jp).unwrap();
        assert_eq!(after.status, DurableStatus::Failed);
        assert_eq!(
            fs::read_to_string(&dst).unwrap(),
            "precious-existing",
            "existing destination must not be overwritten when overwrite=false"
        );
    }
}
