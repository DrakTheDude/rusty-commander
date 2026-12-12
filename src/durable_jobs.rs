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
use crate::provider::files::{copy_into_place_part, measure};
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
    },
    Move {
        pairs: Vec<(PathBuf, PathBuf)>,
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
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let tmp = path.with_extension("json.tmp");
    let data = serde_json::to_vec_pretty(job)?;
    fs::write(&tmp, data).with_context(|| format!("write {}", tmp.display()))?;
    fs::rename(&tmp, path).with_context(|| format!("replace {}", path.display()))?;
    Ok(())
}

pub fn load_job(path: &Path) -> Result<DurableJob> {
    let raw = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    serde_json::from_str(&raw).with_context(|| format!("parse {}", path.display()))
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
                Some(pid) => !pid_alive(pid),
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
    fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    let id = make_job_id();
    let now = now_epoch();
    let log_path = matches!(spec, DurableSpec::Shell { .. }).then(|| job_log_path(dir, &id));
    let mut job = DurableJob {
        id: id.clone(),
        label: sanitize(&label.into()),
        kind: spec.kind().into(),
        status: DurableStatus::Queued,
        pid: None,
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
    job.pid = Some(child.id());
    let _ = save_atomic(&json_path, &job);
    Ok(job)
}

/// Request clean cancellation of a running durable job.
pub fn cancel_job(dir: &Path, id: &str) -> Result<String> {
    let json_path = job_json_path(dir, id);
    let job = load_job(&json_path)?;
    if !job.status.is_active() {
        bail!("{} is already {}", job.label, job.status.label());
    }
    let _ = fs::write(job_cancel_path(dir, id), b"cancel\n");
    if let Some(pid) = job.pid
        && pid_alive(pid)
    {
        // Signal both the worker and (for shell jobs) its session process group cleanly.
        // SAFETY: SIGTERM asks the worker to stop cleanly and clean up any `.drax-partial`.
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGTERM);
        }
    }
    Ok(format!("Cancelling durable job: {}", job.label))
}

/// Remove a finished/cancelled/failed durable job record and its log from disk.
pub fn remove_job(dir: &Path, id: &str) -> Result<String> {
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
        if !job.status.is_active() {
            let _ = fs::remove_file(job_json_path(dir, &job.id));
            let _ = fs::remove_file(job_cancel_path(dir, &job.id));
            let _ = fs::remove_file(job_log_path(dir, &job.id));
            removed += 1;
        }
    }
    removed
}

/// Tail the last `max_lines` of a durable job's log (if any).
pub fn tail_log(job: &DurableJob, max_lines: usize) -> Vec<String> {
    let Some(p) = &job.log_path else {
        return Vec::new();
    };
    let Ok(raw) = fs::read_to_string(p) else {
        return Vec::new();
    };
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
    job.status = DurableStatus::Running;
    job.pid = Some(std::process::id());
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
        DurableSpec::Copy { pairs } => {
            let mut grand = 0u64;
            for (src, _) in pairs {
                grand += measure(src, ctx)?;
            }
            ctx.progress(0, Some(grand));
            let mut moved = 0u64;
            for (src, dst) in pairs {
                ctx.check()?;
                moved += copy_into_place_part(src, dst, ctx, moved, Some(grand))?;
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
        DurableSpec::Move { pairs } => {
            // Try instant same-filesystem rename first; only measure and copy EXDEV pairs.
            let mut cross_fs: Vec<(&PathBuf, &PathBuf)> = Vec::new();
            for (src, dst) in pairs {
                ctx.check()?;
                match fs::rename(src, dst) {
                    Ok(()) => {}
                    Err(err) if err.raw_os_error() == Some(18) => cross_fs.push((src, dst)),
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
                    moved += copy_into_place_part(src, dst, ctx, moved, Some(grand))?;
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

    let mut log_file = log_path.and_then(|p| fs::File::create(p).ok());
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
    pub running: Vec<DurableJob>,
}

impl DurableMonitor {
    pub fn new(dir: PathBuf, enabled: bool) -> Self {
        let mut m = Self {
            dir,
            enabled,
            last_poll: None,
            seen: HashMap::new(),
            running: Vec::new(),
        };
        if enabled {
            // Seed `seen` on startup so old finished jobs don't spam verdicts, while still
            // tracking any currently active jobs that survived a previous session!
            let all = list_jobs(&m.dir);
            for j in &all {
                m.seen.insert(j.id.clone(), j.status);
            }
            m.running = all.into_iter().filter(|j| j.status.is_active()).collect();
            m.last_poll = Some(Instant::now());
        }
        m
    }

    pub fn dir(&self) -> &Path {
        &self.dir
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
        let mut landed = Vec::new();
        let mut active = Vec::new();

        for job in all {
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
}
