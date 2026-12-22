//! What this machine can do: sudo, systemd, Docker. Probed in the background (Docker can take
//! a moment to answer) and again every half minute, since a daemon can start or stop while we
//! run. Panels that need a missing capability are greyed out in F2 with the reason, and the
//! top bar shows a badge per capability, red when missing.

#[cfg(not(target_os = "macos"))]
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Cap {
    /// Not probed yet.
    Unknown,
    Ok(String),
    /// Usable, with a catch worth knowing (not in the sudo group).
    Warn(String),
    Missing(String),
}

impl Cap {
    pub fn why(&self) -> &str {
        match self {
            Cap::Unknown => "checking…",
            Cap::Ok(s) | Cap::Warn(s) | Cap::Missing(s) => s,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Caps {
    pub sudo: Cap,
    pub systemd: Cap,
    pub docker: Cap,
    pub llm: Cap,
    pub k8s: Cap,
}

impl Default for Caps {
    fn default() -> Self {
        Self {
            sudo: Cap::Unknown,
            systemd: Cap::Unknown,
            docker: Cap::Unknown,
            llm: Cap::Unknown,
            k8s: Cap::Unknown,
        }
    }
}

/// Platform label for the host service manager badge (`launchd` on macOS, `systemd` on Linux).
pub const SERVICE_MGR_LABEL: &str = if cfg!(target_os = "macos") {
    "launchd"
} else {
    "systemd"
};

impl Caps {
    /// (badge name, state), in top-bar order. `k8s` appears on the top bar when kubectl/contexts
    /// are present so non-Kubernetes machines are not nagged by a red badge.
    pub fn list(&self) -> Vec<(&'static str, &Cap)> {
        let mut out = vec![
            ("sudo", &self.sudo),
            (SERVICE_MGR_LABEL, &self.systemd),
            ("docker", &self.docker),
            ("llm", &self.llm),
        ];
        if matches!(self.k8s, Cap::Ok(_) | Cap::Warn(_)) {
            out.push(("k8s", &self.k8s));
        }
        out
    }
}

/// Background prober. The UI reads the last result; it never waits for a probe.
pub struct Probe {
    caps: Arc<Mutex<Caps>>,
    llm_url: Arc<Mutex<String>>,
    llm_models: Arc<Mutex<Vec<String>>>,
    busy: Arc<AtomicBool>,
    last: Option<Instant>,
    /// Tests pin the capabilities instead of asking the machine.
    pinned: bool,
}

const EVERY: Duration = Duration::from_secs(30);

impl Probe {
    pub fn start(llm_url: String) -> Self {
        let mut p = Self {
            caps: Arc::default(),
            llm_url: Arc::new(Mutex::new(llm_url)),
            llm_models: Arc::default(),
            busy: Arc::default(),
            last: None,
            pinned: false,
        };
        p.refresh();
        p
    }

    pub fn pinned(caps: Caps) -> Self {
        Self {
            caps: Arc::new(Mutex::new(caps)),
            llm_url: Arc::new(Mutex::new(crate::llm::DEFAULT_LLM_URL.into())),
            llm_models: Arc::default(),
            busy: Arc::default(),
            last: None,
            pinned: true,
        }
    }

    pub fn set_llm_models(&self, models: Vec<String>) {
        if let Ok(mut m) = self.llm_models.lock() {
            *m = models;
        }
    }

    pub fn llm_models(&self) -> Vec<String> {
        self.llm_models
            .lock()
            .map(|m| m.clone())
            .unwrap_or_default()
    }

    pub fn set_llm_url(&mut self, url: &str) {
        let changed = self
            .llm_url
            .lock()
            .map(|mut u| {
                if *u != url {
                    *u = url.to_string();
                    true
                } else {
                    false
                }
            })
            .unwrap_or(false);
        if changed && !self.pinned {
            self.set_llm_models(Vec::new());
            self.refresh();
        }
    }

    pub fn get(&self) -> Caps {
        self.caps.lock().map(|c| c.clone()).unwrap_or_default()
    }

    /// Start a probe now, unless one is running.
    pub fn refresh(&mut self) {
        if self.pinned || self.busy.swap(true, Ordering::AcqRel) {
            return;
        }
        self.last = Some(Instant::now());
        let (caps, models_slot, busy) = (
            self.caps.clone(),
            self.llm_models.clone(),
            self.busy.clone(),
        );
        let url = self.llm_url.lock().map(|u| u.clone()).unwrap_or_default();
        std::thread::spawn(move || {
            struct ResetBusy(Arc<AtomicBool>);
            impl Drop for ResetBusy {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::Release);
                }
            }
            let _guard = ResetBusy(busy);
            let (llm_cap, found_models) = probe_llm(&url);
            let found = Caps {
                sudo: probe_sudo(),
                systemd: probe_systemd(),
                docker: probe_docker(),
                llm: llm_cap,
                k8s: probe_k8s(),
            };
            if let Ok(mut m) = models_slot.lock() {
                *m = found_models;
            }
            if let Ok(mut c) = caps.lock() {
                *c = found;
            }
        });
    }

    pub fn tick(&mut self) {
        if self.last.is_none_or(|t| t.elapsed() >= EVERY) {
            self.refresh();
        }
    }
}

/// Maximum stdout/stderr captured from any child command (prevents archive-bomb / CLI OOM).
const MAX_CMD_STDOUT: u64 = 16 * 1024 * 1024; // 16 MiB
const MAX_CMD_STDERR: u64 = 2 * 1024 * 1024; // 2 MiB

/// Run a command with both a wall-clock timeout and bounded stdout/stderr capture,
/// multiplexing both pipes via `libc::poll` directly on the calling thread (zero extra OS threads).
/// A hung or flooding child (e.g. archive bomb) has its process group killed and reaped immediately.
pub fn output_within(cmd: &mut Command, limit: Duration) -> Result<Output> {
    use std::io::{ErrorKind, Read};
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;

    fn set_nonblocking(fd: libc::c_int) {
        // SAFETY: valid open pipe file descriptor owned by `ChildStdout`/`ChildStderr`.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            if flags >= 0 {
                let _ = libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
            }
        }
    }

    fn kill_and_reap(child: &mut std::process::Child, pid: libc::pid_t) {
        // SAFETY: child was spawned with `process_group(0)`, so `-pid` targets its isolated group.
        unsafe { libc::kill(-pid, libc::SIGKILL) };
        let _ = child.wait();
    }

    enum Drain {
        Open,
        Eof,
        Overflow,
    }

    fn drain_pipe(pipe: &mut impl Read, buf: &mut Vec<u8>, cap: u64) -> Drain {
        let mut chunk = [0u8; 16384];
        loop {
            match pipe.read(&mut chunk) {
                Ok(0) => return Drain::Eof,
                Ok(n) => {
                    if (buf.len() + n) as u64 > cap {
                        return Drain::Overflow;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => return Drain::Open,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(_) => return Drain::Eof,
            }
        }
    }

    cmd.process_group(0);
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let pid = child.id() as libc::pid_t;
    let deadline = Instant::now() + limit;

    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let out_fd = stdout_pipe.as_ref().map_or(-1, AsRawFd::as_raw_fd);
    let err_fd = stderr_pipe.as_ref().map_or(-1, AsRawFd::as_raw_fd);
    if out_fd >= 0 {
        set_nonblocking(out_fd);
    }
    if err_fd >= 0 {
        set_nonblocking(err_fd);
    }

    let mut stdout_buf = Vec::new();
    let mut stderr_buf = Vec::new();
    let mut out_open = out_fd >= 0;
    let mut err_open = err_fd >= 0;

    while out_open || err_open {
        let now = Instant::now();
        if now >= deadline {
            drop(stdout_pipe);
            drop(stderr_pipe);
            kill_and_reap(&mut child, pid);
            bail!("no answer within {} s", limit.as_secs());
        }

        let mut pfds = [libc::pollfd {
            fd: -1,
            events: 0,
            revents: 0,
        }; 2];
        let mut nfds = 0usize;
        let out_slot = if out_open {
            pfds[nfds] = libc::pollfd {
                fd: out_fd,
                events: libc::POLLIN,
                revents: 0,
            };
            nfds += 1;
            Some(nfds - 1)
        } else {
            None
        };
        let err_slot = if err_open {
            pfds[nfds] = libc::pollfd {
                fd: err_fd,
                events: libc::POLLIN,
                revents: 0,
            };
            nfds += 1;
            Some(nfds - 1)
        } else {
            None
        };

        let timeout_ms = deadline
            .saturating_duration_since(now)
            .as_millis()
            .clamp(1, libc::c_int::MAX as u128) as libc::c_int;
        // SAFETY: `pfds` points to `nfds` initialized `pollfd` entries on the stack.
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), nfds as libc::nfds_t, timeout_ms) };
        if rc < 0 {
            if std::io::Error::last_os_error().kind() == ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if rc == 0 {
            continue;
        }

        if let (Some(idx), Some(pipe)) = (out_slot, stdout_pipe.as_mut())
            && pfds[idx].revents != 0
        {
            match drain_pipe(pipe, &mut stdout_buf, MAX_CMD_STDOUT) {
                Drain::Open => {}
                Drain::Eof => out_open = false,
                Drain::Overflow => {
                    drop(stdout_pipe);
                    drop(stderr_pipe);
                    kill_and_reap(&mut child, pid);
                    bail!("command output exceeded safety limit");
                }
            }
        }
        if let (Some(idx), Some(pipe)) = (err_slot, stderr_pipe.as_mut())
            && pfds[idx].revents != 0
        {
            match drain_pipe(pipe, &mut stderr_buf, MAX_CMD_STDERR) {
                Drain::Open => {}
                Drain::Eof => err_open = false,
                Drain::Overflow => {
                    drop(stdout_pipe);
                    drop(stderr_pipe);
                    kill_and_reap(&mut child, pid);
                    bail!("command output exceeded safety limit");
                }
            }
        }
    }

    drop(stdout_pipe);
    drop(stderr_pipe);

    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Output {
                status,
                stdout: stdout_buf,
                stderr: stderr_buf,
            });
        }
        if Instant::now() >= deadline {
            kill_and_reap(&mut child, pid);
            bail!("no answer within {} s", limit.as_secs());
        }
        std::thread::sleep(Duration::from_millis(4));
    }
}

pub fn in_path(bin: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|p| {
        std::env::split_paths(&p).any(|d| {
            let f = d.join(bin);
            f.is_file()
                && std::fs::metadata(&f).is_ok_and(|m| {
                    std::os::unix::fs::PermissionsExt::mode(&m.permissions()) & 0o111 != 0
                })
        })
    })
}

fn probe_sudo() -> Cap {
    // SAFETY: geteuid has no preconditions and cannot fail.
    if unsafe { libc::geteuid() } == 0 {
        return Cap::Ok("running as root".into());
    }
    if !in_path("sudo") {
        return Cap::Missing(
            "sudo is not installed: apt, systemctl and other privileged actions cannot run".into(),
        );
    }
    let groups = output_within(Command::new("id").arg("-nG"), Duration::from_secs(2))
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    sudo_from_groups(&groups)
}

pub fn sudo_from_groups(groups: &str) -> Cap {
    if groups
        .split_whitespace()
        .any(|g| matches!(g, "sudo" | "admin" | "wheel"))
    {
        Cap::Ok("sudo installed; you are in an admin group".into())
    } else {
        Cap::Warn("sudo is installed, but you are not in the sudo group".into())
    }
}

fn probe_systemd() -> Cap {
    #[cfg(target_os = "macos")]
    {
        if std::path::Path::new("/bin/launchctl").is_file() || in_path("launchctl") {
            Cap::Ok("launchd is running".into())
        } else {
            Cap::Missing("launchctl is not available".into())
        }
    }
    #[cfg(not(target_os = "macos"))]
    if Path::new("/run/systemd/system").is_dir() {
        Cap::Ok("systemd is running".into())
    } else {
        Cap::Missing("systemd is not running (on WSL: [boot] systemd=true in /etc/wsl.conf)".into())
    }
}

fn probe_docker() -> Cap {
    if !in_path("docker") {
        return Cap::Missing("docker is not installed".into());
    }
    let out = output_within(
        Command::new("docker").args(["version", "--format", "{{.Server.Version}}"]),
        Duration::from_secs(3),
    );
    match out {
        Ok(o) if o.status.success() => Cap::Ok(format!(
            "Docker {}",
            String::from_utf8_lossy(&o.stdout).trim()
        )),
        Ok(o) => docker_problem(&String::from_utf8_lossy(&o.stderr)),
        Err(e) => Cap::Missing(format!("Docker did not answer: {e}")),
    }
}

/// Turn the CLI's complaint into what to do about it.
pub fn docker_problem(stderr: &str) -> Cap {
    let s = stderr.to_lowercase();
    Cap::Missing(if s.contains("permission denied") {
        "no permission for the Docker socket: join the docker group, then log in again".into()
    } else if s.contains("cannot connect")
        || s.contains("failed to connect")
        || s.contains("is the docker daemon running")
    {
        // Docker 29 says "failed to connect to the docker API"; older ones "Cannot connect".
        "Docker is installed but not running (or DOCKER_HOST points elsewhere)".into()
    } else {
        let first = stderr.lines().next().unwrap_or("docker failed").trim();
        crate::provider::sanitize(first)
    })
}

fn probe_k8s() -> Cap {
    if !in_path("kubectl") {
        return Cap::Missing("kubectl is not installed".into());
    }
    let out = output_within(
        Command::new("kubectl").args(["config", "get-contexts", "-o", "name"]),
        Duration::from_secs(3),
    );
    match out {
        Ok(o) if o.status.success() => {
            let contexts: Vec<String> = String::from_utf8_lossy(&o.stdout)
                .lines()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(crate::provider::sanitize)
                .collect();
            if contexts.is_empty() {
                return Cap::Missing("no kubeconfig contexts found (~/.kube/config)".into());
            }
            let current = output_within(
                Command::new("kubectl").args(["config", "current-context"]),
                Duration::from_secs(2),
            )
            .ok()
            .filter(|c| c.status.success())
            .map(|c| crate::provider::sanitize(String::from_utf8_lossy(&c.stdout).trim()))
            .filter(|s| !s.is_empty());
            match current {
                Some(cur) => Cap::Ok(format!("context {cur} ({} configured)", contexts.len())),
                None => Cap::Warn(format!(
                    "{} kubeconfig context(s), none active",
                    contexts.len()
                )),
            }
        }
        Ok(o) => {
            let err = String::from_utf8_lossy(&o.stderr);
            let first = err.lines().next().unwrap_or("kubectl config failed").trim();
            Cap::Missing(crate::provider::sanitize(first))
        }
        Err(e) => Cap::Missing(format!("kubectl did not answer: {e}")),
    }
}

fn probe_llm(url: &str) -> (Cap, Vec<String>) {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return (
            Cap::Missing("no LLM endpoint configured (set it in Ctrl+S Settings)".into()),
            Vec::new(),
        );
    }
    match crate::llm::list_models(trimmed, Duration::from_secs(2)) {
        Ok(models) if models.is_empty() => (
            Cap::Warn(format!("{trimmed} is up, but reported no models")),
            Vec::new(),
        ),
        Ok(models) => {
            let cap = Cap::Ok(format!(
                "{trimmed} ({} model{})",
                models.len(),
                if models.len() == 1 { "" } else { "s" }
            ));
            (cap, models)
        }
        Err(e) => (
            Cap::Missing(format!(
                "{trimmed}: {}",
                crate::provider::sanitize(&format!("{e:#}"))
            )),
            Vec::new(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sudo_needs_an_admin_group() {
        assert!(matches!(
            sudo_from_groups("drax adm sudo docker"),
            Cap::Ok(_)
        ));
        assert!(matches!(sudo_from_groups("me wheel"), Cap::Ok(_)));
        assert!(matches!(sudo_from_groups("drax sudoers-ish"), Cap::Warn(_)));
    }

    #[test]
    fn docker_errors_say_what_to_do() {
        let perm = docker_problem(
            "permission denied while trying to connect to the Docker daemon socket at unix:///var/run/docker.sock",
        );
        assert!(perm.why().contains("docker group"), "{perm:?}");
        let down = docker_problem(
            "Cannot connect to the Docker daemon at unix:///var/run/docker.sock. Is the docker daemon running?",
        );
        assert!(down.why().contains("not running"), "{down:?}");
        let new = docker_problem(
            "failed to connect to the docker API at unix:///x.sock; check if the path is correct and if the daemon is running: dial unix /x.sock: connect: no such file or directory",
        );
        assert!(
            new.why().contains("not running"),
            "Docker 29 wording: {new:?}"
        );
    }

    #[test]
    fn a_hung_command_is_cut_off() {
        let t = Instant::now();
        let r = output_within(Command::new("sleep").arg("5"), Duration::from_millis(200));
        assert!(r.is_err());
        assert!(t.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn concurrent_stdout_and_stderr_pipes_never_deadlock_and_overflow_kills() {
        // 1. Interleaved 256 KiB stdout + 256 KiB stderr exceeds OS pipe buffers (16-64 KiB)
        // and must drain cleanly without deadlocking on zero extra threads.
        let out = output_within(
            Command::new("/bin/sh").args([
                "-c",
                "dd if=/dev/zero bs=4096 count=64 2>/dev/null; dd if=/dev/zero bs=4096 count=64 >&2 2>/dev/null",
            ]),
            Duration::from_secs(3),
        )
        .unwrap();
        assert!(out.status.success());
        assert_eq!(out.stdout.len(), 262_144);

        // 2. Stderr flood exceeding 2 MiB is killed and reaped immediately with safety error.
        let err = output_within(
            Command::new("/bin/sh").args(["-c", "yes x >&2"]),
            Duration::from_secs(3),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("exceeded safety limit"),
            "unexpected error: {err}"
        );
    }
}
