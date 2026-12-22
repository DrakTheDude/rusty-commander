//! Processes, read straight from /proc (no `ps` output to parse).
//!
//! Rules:
//! - F8 Term sends SIGTERM. F7 Kill (SIGKILL) is a separate decision the person makes, never an
//!   automatic escalation.
//! - Success is the process being gone, not `kill` returning 0.
//! - A row is a PID *and* its start time. PIDs get reused; the second press of an armed key
//!   must hit the process the first press showed, or nothing.
//! - Never offered: this app and its ancestors (killing them kills us), init/systemd, sshd,
//!   dbus, the journal and the login manager.
//! - Kernel threads are left out of the list, as htop does by default.

use std::collections::HashMap;
use std::fs;
#[cfg(not(target_os = "macos"))]
use std::os::unix::fs::MetadataExt;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use ratatui::layout::Constraint;

use super::{
    ActionCtx, ActionDef, Column, Item, ItemKind, JobSpec, LISTING_CAP, Nav, Outcome, Provider,
    Source, TerminalRun, Verify, sanitize,
};
use crate::jobs::JobEnd;

/// Processes nobody should end from a file manager.
const DENY: [&str; 12] = [
    "systemd",
    "init",
    "launchd",
    "WindowServer",
    "loginwindow",
    "sshd",
    "dbus-daemon",
    "dbus-broker",
    "systemd-journal",
    "systemd-logind",
    "systemd-udevd",
    "Xwayland",
];

/// How long F8 waits for a SIGTERM to take before saying it did not.
const TERM_WAIT: Duration = Duration::from_secs(3);

#[derive(Clone, Debug, PartialEq)]
pub struct Stat {
    pub pid: u32,
    pub comm: String,
    pub state: char,
    pub ppid: u32,
    /// utime + stime, in clock ticks.
    pub ticks: u64,
    pub threads: u64,
    /// Clock ticks after boot. With the PID, this names one process for its whole life.
    pub start: u64,
    /// Resident pages.
    pub rss: u64,
}

/// `/proc/<pid>/stat`. The command name is in parentheses and may itself contain spaces and
/// parentheses (`(a) b)`), so the fields after it are found from the *last* `)`.
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub fn parse_stat(text: &str) -> Option<Stat> {
    let open = text.find('(')?;
    let close = text.rfind(')')?;
    let pid = text[..open].trim().parse().ok()?;
    let comm = text[open + 1..close].to_string();
    let f: Vec<&str> = text[close + 1..].split_whitespace().collect();
    let num = |i: usize| f.get(i).and_then(|x| x.parse::<u64>().ok());
    Some(Stat {
        pid,
        comm,
        state: f.first()?.chars().next()?,
        ppid: num(1)? as u32,
        ticks: num(11)? + num(12)?,
        threads: num(17)?,
        start: num(19)?,
        rss: num(21)?,
    })
}

#[cfg(not(target_os = "macos"))]
pub fn read_stat(pid: u32) -> Option<Stat> {
    parse_stat(&fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
}

/// Deterministic 64-bit FNV-1a hash of a process start-time string (never 0).
#[cfg(any(target_os = "macos", test))]
fn hash_lstart(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h.max(1)
}

/// Parse one line of macOS `ps -o pid=,ppid=,uid=,state=,pcpu=,rss=,lstart=,command=`.
/// Returns `(Stat, uid, cpu_pct, full_cmd, rss_bytes, raw_lstart)`.
#[cfg(any(target_os = "macos", test))]
pub fn parse_macos_ps_line(line: &str) -> Option<(Stat, u32, f64, String, u64, String)> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Fixed leading columns: pid, ppid, uid, state, pcpu, rss(KiB), plus 5-token lstart
    // (`Sun Dec 13 10:15:22 2026`), followed by the full command line.
    let mut parts = trimmed.split_whitespace();
    let pid: u32 = parts.next()?.parse().ok()?;
    let ppid: u32 = parts.next()?.parse().ok()?;
    let uid: u32 = parts.next()?.parse().ok()?;
    let raw_state = parts.next()?;
    let cpu: f64 = parts.next()?.parse().unwrap_or(0.0);
    let rss_kib: u64 = parts.next()?.parse().unwrap_or(0);
    let l0 = parts.next()?;
    let l1 = parts.next()?;
    let l2 = parts.next()?;
    let l3 = parts.next()?;
    let l4 = parts.next()?;
    // With `LC_ALL=C TZ=UTC0`, lstart is always `Day Mon DD HH:MM:SS YYYY`.
    // Reject unexpected shapes instead of mis-parsing a shifted token as `comm`.
    if !l3.contains(':') || l4.len() != 4 || !l4.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let lstart = format!("{l0} {l1} {l2} {l3} {l4}");
    let rest: Vec<&str> = parts.collect();
    if rest.is_empty() {
        return None;
    }
    let cmd = rest.join(" ");
    let first = rest[0].trim_start_matches('-');
    let comm = first
        .rsplit('/')
        .next()
        .unwrap_or(first)
        .trim_end_matches(':')
        .trim_matches(&['(', ')'][..])
        .to_string();
    let state = match raw_state.chars().next().unwrap_or('?') {
        // BSD 'U' is uninterruptible wait (Linux 'D').
        'U' => 'D',
        c => c,
    };
    let stat = Stat {
        pid,
        comm,
        state,
        ppid,
        ticks: 0,
        threads: 1,
        start: hash_lstart(&lstart),
        rss: rss_kib,
    };
    Some((stat, uid, cpu, cmd, rss_kib.saturating_mul(1024), lstart))
}

#[cfg(target_os = "macos")]
pub fn read_stat(pid: u32) -> Option<Stat> {
    let mut cmd = std::process::Command::new("/bin/ps");
    cmd.env("LC_ALL", "C")
        .env("TZ", "UTC0")
        .args([
            "-p",
            &pid.to_string(),
            "-o",
            "pid=,ppid=,uid=,state=,pcpu=,rss=,lstart=,command=",
        ]);
    let out = crate::caps::output_within(&mut cmd, Duration::from_secs(2)).ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines()
        .find_map(parse_macos_ps_line)
        .map(|(st, _, _, _, _, _)| st)
}

/// Is the process that was `pid` started at `start` still alive? A zombie counts as gone: it
/// has exited and only waits for its parent to collect the exit status.
pub fn alive(pid: u32, start: u64) -> bool {
    read_stat(pid).is_some_and(|s| s.start == start && s.state != 'Z')
}

fn sysconf(name: libc::c_int, fallback: u64) -> u64 {
    // SAFETY: sysconf only reads a configuration value.
    let v = unsafe { libc::sysconf(name) };
    if v > 0 { v as u64 } else { fallback }
}

fn users() -> HashMap<u32, String> {
    fs::read_to_string("/etc/passwd")
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split(':').collect();
            Some((f.get(2)?.parse().ok()?, f.first()?.to_string()))
        })
        .collect()
}

#[cfg(not(target_os = "macos"))]
fn boot_time() -> Option<i64> {
    fs::read_to_string("/proc/stat")
        .ok()?
        .lines()
        .find_map(|l| l.strip_prefix("btime "))?
        .trim()
        .parse()
        .ok()
}

#[cfg(target_os = "macos")]
fn boot_time() -> Option<i64> {
    // On macOS `Stat.start` is a hash of `lstart`, not ticks since boot; `Proc.started` holds
    // the human-readable launch timestamp directly.
    None
}

#[derive(Clone, Debug)]
pub struct Proc {
    pub stat: Stat,
    pub uid: u32,
    pub user: String,
    /// Full command line, or `[comm]` when there is none.
    pub cmd: String,
    /// Percent of one core since the last sample, like top. None on the first sample.
    pub cpu: Option<f64>,
    pub mem: u64,
    /// Raw launch timestamp string on platforms where `stat.start` is hashed (`lstart` on macOS).
    #[cfg(target_os = "macos")]
    pub started: String,
}

impl Proc {
    pub fn key(&self) -> String {
        format!("{}:{}", self.stat.pid, self.stat.start)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sort {
    Cpu,
    Mem,
    Pid,
    Name,
}

impl Sort {
    fn next(self) -> Self {
        match self {
            Sort::Cpu => Sort::Mem,
            Sort::Mem => Sort::Pid,
            Sort::Pid => Sort::Name,
            Sort::Name => Sort::Cpu,
        }
    }
    fn label(self) -> &'static str {
        match self {
            Sort::Cpu => "CPU",
            Sort::Mem => "memory",
            Sort::Pid => "PID",
            Sort::Name => "name",
        }
    }
}

/// Why a process may not be ended from here, if it may not.
pub fn protected(p: &Proc, ancestors: &[u32]) -> Option<&'static str> {
    if p.stat.pid == std::process::id() {
        Some("this is rusty-commander itself")
    } else if ancestors.contains(&p.stat.pid) {
        Some("runs this app; ending it would end this session")
    } else if p.stat.pid == 1 || DENY.contains(&p.stat.comm.as_str()) {
        Some("a system process; ending it can take the machine down")
    } else {
        None
    }
}

pub struct ProcessesProvider {
    procs: Vec<Proc>,
    items: Vec<Item>,
    /// Maps display row index in `items` to `procs` index (`None` for section headers).
    row_map: Vec<Option<usize>>,
    /// Previous CPU ticks per process key, and when they were read.
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    last: HashMap<String, u64>,
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    last_at: Option<Instant>,
    users: HashMap<u32, String>,
    ancestors: Vec<u32>,
    sort: Sort,
    mine_only: bool,
    me: u32,
    tck: u64,
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    page: u64,
    boot: Option<i64>,
    total: usize,
}

impl ProcessesProvider {
    pub fn new() -> Result<Self> {
        let mut p = Self {
            procs: Vec::new(),
            items: Vec::new(),
            row_map: Vec::new(),
            last: HashMap::new(),
            last_at: None,
            users: users(),
            ancestors: Vec::new(),
            sort: Sort::Cpu,
            mine_only: false,
            // SAFETY: getuid has no preconditions and cannot fail.
            me: unsafe { libc::getuid() },
            tck: sysconf(libc::_SC_CLK_TCK, 100),
            page: sysconf(libc::_SC_PAGESIZE, 4096),
            boot: boot_time(),
            total: 0,
        };
        p.refresh()?;
        Ok(p)
    }

    fn proc_opt(&self, idx: usize) -> Option<&Proc> {
        let pi = (*self.row_map.get(idx)?)?;
        self.procs.get(pi)
    }

    fn proc_at(&self, idx: usize) -> Result<&Proc> {
        self.proc_opt(idx).ok_or_else(|| anyhow::anyhow!("nothing selected"))
    }

    fn sort_and_build(&mut self) {
        match self.sort {
            Sort::Cpu => self.procs.sort_by(|a, b| {
                b.cpu
                    .unwrap_or(0.0)
                    .total_cmp(&a.cpu.unwrap_or(0.0))
                    .then(b.mem.cmp(&a.mem))
            }),
            Sort::Mem => self.procs.sort_by_key(|p| std::cmp::Reverse(p.mem)),
            Sort::Pid => self.procs.sort_by_key(|p| p.stat.pid),
            Sort::Name => self.procs.sort_by_key(|p| p.stat.comm.to_lowercase()),
        }
        let mut attention: Vec<usize> = Vec::new();
        let mut active: Vec<usize> = Vec::new();
        let mut mine: Vec<usize> = Vec::new();
        let mut system: Vec<usize> = Vec::new();
        for (i, p) in self.procs.iter().enumerate() {
            if matches!(p.stat.state, 'Z' | 'D') {
                attention.push(i);
            } else if p.cpu.is_some_and(|c| c >= 1.0) {
                active.push(i);
            } else if p.uid == self.me {
                mine.push(i);
            } else {
                system.push(i);
            }
        }
        let groups = [
            ("Attention", attention),
            ("Active", active),
            ("Your Processes", mine),
            ("System & Services", system),
        ];
        self.items.clear();
        self.row_map.clear();
        for (label, indices) in groups {
            if indices.is_empty() {
                continue;
            }
            let total_mem: u64 = indices.iter().map(|&i| self.procs[i].mem).sum();
            let header = if total_mem > 0 {
                format!(
                    "░▒▓ {label} ({} · {}) ▓▒░",
                    indices.len(),
                    crate::provider::perf::bytes(total_mem as f64)
                )
            } else {
                format!("░▒▓ {label} ({}) ▓▒░", indices.len())
            };
            self.items.push(Item {
                key: format!("h:proc:{label}"),
                name: header,
                cols: vec![String::new(); 4],
                kind: ItemKind::Header,
            });
            self.row_map.push(None);
            for i in indices {
                let p = &self.procs[i];
                let user_clean = sanitize(&p.user);
                let user_fit = if user_clean.chars().count() > 9 {
                    let keep: String = user_clean.chars().take(8).collect();
                    format!("{keep}…")
                } else {
                    user_clean
                };
                self.items.push(Item {
                    key: p.key(),
                    name: compact_proc_cmd(&p.cmd),
                    cols: vec![
                        p.stat.pid.to_string(),
                        user_fit,
                        p.cpu.map_or_else(String::new, |c| format!("{c:.1}")),
                        crate::provider::perf::bytes(p.mem as f64),
                    ],
                    kind: match p.stat.state {
                        'Z' | 'D' => ItemKind::Warn,
                        _ if protected(p, &self.ancestors).is_some() => ItemKind::Dim,
                        _ if p.uid == self.me => ItemKind::File,
                        _ => ItemKind::Dim,
                    },
                });
                self.row_map.push(Some(i));
            }
        }
    }

    /// End a process: our own with a signal on a worker; someone else's through sudo in the
    /// terminal. Either way the verdict is whether it is gone.
    fn end(&self, idx: usize, sig: libc::c_int) -> Result<Outcome> {
        let p = self.proc_at(idx)?;
        if let Some(why) = protected(p, &self.ancestors) {
            bail!("{} {}: {why}", p.stat.pid, sanitize(&p.stat.comm));
        }
        let (pid, start) = (p.stat.pid, p.stat.start);
        let name = format!("{} ({pid})", sanitize(&p.stat.comm));
        // The PID could have been reused since the list was read: check before signalling.
        if !alive(pid, start) {
            bail!("{name} has already exited");
        }
        let (word, signame) = if sig == libc::SIGKILL {
            ("Kill", "KILL")
        } else {
            ("Term", "TERM")
        };
        if p.uid != self.me && self.me != 0 {
            let verify: Verify = Box::new(move || gone_verdict(&name, pid, start, sig));
            // Re-verify process start time AFTER sudo authenticates so a PID reused
            // during the password prompt can never be signaled.
            #[cfg(not(target_os = "macos"))]
            let inner = format!(
                "s=$(sed 's/.*) //' /proc/{pid}/stat 2>/dev/null | cut -d' ' -f20); \
                 if [ \"$s\" = \"{start}\" ]; then kill -{signame} {pid}; \
                 else echo 'PID {pid} exited or was reused before signal; aborted' >&2; exit 1; fi"
            );
            #[cfg(target_os = "macos")]
            let inner = {
                let expected = super::shell_quote(&p.started);
                format!(
                    "s=$(LC_ALL=C TZ=UTC0 /bin/ps -p {pid} -o lstart= 2>/dev/null | awk '{{$1=$1;print}}'); \
                     if [ \"$s\" = {expected} ]; then kill -{signame} {pid}; \
                     else echo 'PID {pid} exited or was reused before signal; aborted' >&2; exit 1; fi"
                )
            };
            return Ok(Outcome::RunInTerminal(
                TerminalRun::new(format!("sudo sh -c {}", super::shell_quote(&inner)), "/")
                    .verify(verify),
            ));
        }
        Ok(Outcome::Job(JobSpec::new(
            format!("{word} {name}"),
            Some(format!("{pid}:{start}")),
            move |ctx| {
                if !alive(pid, start) {
                    return Ok(JobEnd::Done(format!("{name} had already exited")));
                }
                // SAFETY: kill(2) with a PID we just checked is the process we listed.
                if unsafe { libc::kill(pid as libc::pid_t, sig) } != 0 {
                    bail!("{name}: {}", std::io::Error::last_os_error());
                }
                let t = Instant::now();
                while alive(pid, start) && t.elapsed() < TERM_WAIT {
                    ctx.check()?;
                    std::thread::sleep(Duration::from_millis(50));
                }
                gone_verdict(&name, pid, start, sig).map(JobEnd::Done)
            },
        )))
    }
}

fn compact_proc_cmd(cmd: &str) -> String {
    let trimmed = cmd.trim_start();
    if !trimmed.starts_with('/') {
        return cmd.to_string();
    }
    let (argv0, rest) = match trimmed.find(char::is_whitespace) {
        Some(idx) => (&trimmed[..idx], &trimmed[idx..]),
        None => (trimmed, ""),
    };
    if argv0.len() > 16
        && let Some(base) = argv0.rsplit('/').next().filter(|b| !b.is_empty())
    {
        format!("{base}{rest}")
    } else {
        cmd.to_string()
    }
}

fn gone_verdict(name: &str, pid: u32, start: u64, sig: libc::c_int) -> Result<String> {
    if !alive(pid, start) {
        return Ok(format!("{name} ended"));
    }
    if sig == libc::SIGTERM {
        bail!("{name} is still running after SIGTERM; F7 Kill ends it without asking")
    }
    bail!("{name} is still running after SIGKILL (stuck in the kernel, state D?)")
}

impl Provider for ProcessesProvider {
    fn source(&self) -> Source {
        Source::Processes
    }

    fn title(&self) -> String {
        let whose = if self.mine_only { ", mine" } else { "" };
        format!(
            "Processes: {}{whose}, by {}",
            self.procs.len(),
            self.sort.label()
        )
    }

    fn columns(&self) -> Vec<Column> {
        vec![
            Column::new("Command", Constraint::Fill(1)),
            Column::new("PID", Constraint::Length(7)).right(),
            Column::new("User", Constraint::Length(9)),
            Column::new("CPU%", Constraint::Length(6)).right(),
            Column::new("Mem", Constraint::Length(8)).right(),
        ]
    }

    fn items(&self) -> &[Item] {
        &self.items
    }

    #[cfg(not(target_os = "macos"))]
    fn refresh(&mut self) -> Result<()> {
        let now = Instant::now();
        let raw_dt = self.last_at.map(|t| now.duration_since(t).as_secs_f64());
        let sample_rates = raw_dt.is_none_or(|d| d >= 0.25);
        let dt = raw_dt.filter(|&d| d >= 0.25);
        let prev_cpu: HashMap<String, Option<f64>> = if !sample_rates {
            self.procs.iter().map(|p| (p.key(), p.cpu)).collect()
        } else {
            HashMap::new()
        };
        let mut procs = Vec::new();
        let mut seen = HashMap::new();
        let mut parents = HashMap::new();
        self.total = 0;
        for entry in fs::read_dir("/proc")?.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|s| s.parse::<u32>().ok())
            else {
                continue;
            };
            let Some(stat) = read_stat(pid) else {
                continue; // exited while we looked
            };
            parents.insert(pid, stat.ppid);
            // Kernel threads: kthreadd (2) and its children.
            if pid == 2 || stat.ppid == 2 {
                continue;
            }
            self.total += 1;
            let uid = entry.metadata().map(|m| m.uid()).unwrap_or(0);
            if self.mine_only && uid != self.me {
                continue;
            }
            let key = format!("{pid}:{}", stat.start);
            let cpu = if !sample_rates {
                prev_cpu.get(&key).copied().flatten()
            } else {
                match (dt, self.last.get(&key)) {
                    (Some(dt), Some(before)) if dt > 0.0 => {
                        Some(stat.ticks.saturating_sub(*before) as f64 / self.tck as f64 / dt * 100.0)
                    }
                    _ => None,
                }
            };
            seen.insert(key, stat.ticks);
            let raw = fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
            let cmd = if raw.is_empty() {
                format!("[{}]", stat.comm)
            } else {
                String::from_utf8_lossy(&raw)
                    .split('\0')
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(" ")
            };
            procs.push(Proc {
                mem: stat.rss * self.page,
                stat,
                uid,
                user: self
                    .users
                    .get(&uid)
                    .cloned()
                    .unwrap_or_else(|| uid.to_string()),
                cmd: sanitize(&cmd),
                cpu,
            });
            if procs.len() >= LISTING_CAP {
                break;
            }
        }
        // Walk up from ourselves: these are never offered for ending.
        self.ancestors.clear();
        let mut at = std::process::id();
        while let Some(&pp) = parents.get(&at) {
            if pp == 0 || self.ancestors.contains(&pp) {
                break;
            }
            self.ancestors.push(pp);
            at = pp;
        }
        if sample_rates {
            self.last = seen;
            self.last_at = Some(now);
        } else {
            // Seed baseline ticks for any newly spawned PID so its next >=250ms sample has a delta.
            for (k, v) in seen {
                self.last.entry(k).or_insert(v);
            }
        }
        self.procs = procs;
        self.sort_and_build();
        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn refresh(&mut self) -> Result<()> {
        let mut cmd = std::process::Command::new("/bin/ps");
        cmd.env("LC_ALL", "C")
            .env("TZ", "UTC0")
            .args(["-axo", "pid=,ppid=,uid=,state=,pcpu=,rss=,lstart=,command="]);
        let out = crate::caps::output_within(&mut cmd, Duration::from_secs(4))?;
        let text = String::from_utf8_lossy(&out.stdout);
        let mut procs = Vec::new();
        let mut parents = HashMap::new();
        self.total = 0;
        for line in text.lines() {
            let Some((stat, uid, cpu, cmd, mem, lstart)) = parse_macos_ps_line(line) else {
                continue;
            };
            parents.insert(stat.pid, stat.ppid);
            if stat.pid == 0 {
                continue;
            }
            self.total += 1;
            if self.mine_only && uid != self.me {
                continue;
            }
            procs.push(Proc {
                mem,
                stat,
                uid,
                user: self
                    .users
                    .get(&uid)
                    .cloned()
                    .unwrap_or_else(|| uid.to_string()),
                cmd: sanitize(&cmd),
                cpu: Some(cpu),
                started: lstart,
            });
            if procs.len() >= LISTING_CAP {
                break;
            }
        }
        self.ancestors.clear();
        let mut at = std::process::id();
        while let Some(&pp) = parents.get(&at) {
            if pp == 0 || self.ancestors.contains(&pp) {
                break;
            }
            self.ancestors.push(pp);
            at = pp;
        }
        self.procs = procs;
        self.sort_and_build();
        Ok(())
    }

    fn status(&self, idx: usize) -> String {
        match self.proc_opt(idx) {
            Some(p) => match protected(p, &self.ancestors) {
                Some(why) => format!("{} {}: {why}", p.stat.pid, sanitize(&p.stat.comm)),
                None => format!(
                    "{} {}  {} threads",
                    p.stat.pid,
                    sanitize(&p.stat.comm),
                    p.stat.threads
                ),
            },
            None => String::new(),
        }
    }

    /// Enter: everything about it, as F3.
    fn activate(&mut self, idx: usize) -> Result<Nav> {
        let p = self.proc_at(idx)?;
        let mut rows = self.details(idx);
        rows.extend(self.extra_details(idx));
        Ok(Nav::Outcome(Outcome::Info {
            title: format!("{} {}", p.stat.pid, sanitize(&p.stat.comm)),
            rows,
        }))
    }

    fn action(&self, key: u8, idx: usize) -> Option<ActionDef> {
        let p = self.proc_opt(idx);
        let guard = p.and_then(|p| protected(p, &self.ancestors));
        let zombie = p.is_some_and(|p| p.stat.state == 'Z');
        const NOTHING: &str = "nothing selected";
        const ZOMBIE: &str = "already exited; its parent has not collected it";
        Some(match key {
            4 => ActionDef::new(if self.mine_only { "All" } else { "Mine" }),
            6 => ActionDef::new("Sort"),
            7 => ActionDef::new("Kill")
                .destructive()
                .withheld_if(p.is_none(), NOTHING)
                .withheld_if(zombie, ZOMBIE)
                .withheld_if(guard.is_some(), guard.unwrap_or("")),
            8 => ActionDef::new("Term")
                .destructive()
                .withheld_if(p.is_none(), NOTHING)
                .withheld_if(zombie, ZOMBIE)
                .withheld_if(guard.is_some(), guard.unwrap_or("")),
            _ => return None,
        })
    }

    fn perform(&mut self, key: u8, idx: usize, _ctx: &ActionCtx) -> Result<Outcome> {
        match key {
            4 => {
                self.mine_only = !self.mine_only;
                self.refresh()?;
                Ok(Outcome::Done(if self.mine_only {
                    "Showing your processes only (F4 for all)".into()
                } else {
                    "Showing every user's processes".into()
                }))
            }
            6 => {
                self.sort = self.sort.next();
                self.sort_and_build();
                Ok(Outcome::Done(format!("Sorted by {}", self.sort.label())))
            }
            7 => self.end(idx, libc::SIGKILL),
            8 => self.end(idx, libc::SIGTERM),
            _ => bail!("F{key} does nothing here"),
        }
    }

    fn details(&self, idx: usize) -> Vec<(String, String)> {
        let Some(p) = self.proc_opt(idx) else {
            return vec![];
        };
        let s = &p.stat;
        let parent = self
            .procs
            .iter()
            .find(|q| q.stat.pid == s.ppid)
            .map_or(String::new(), |q| format!(" ({})", sanitize(&q.stat.comm)));
        #[cfg(not(target_os = "macos"))]
        let started = self
            .boot
            .map(|b| b + (s.start / self.tck) as i64)
            .and_then(|t| chrono::DateTime::from_timestamp(t, 0))
            .map(|t| {
                t.with_timezone(&chrono::Local)
                    .format("%d.%m.%y %H:%M:%S")
                    .to_string()
            })
            .unwrap_or_default();
        #[cfg(target_os = "macos")]
        let started = {
            let _ = (self.boot, self.tck);
            sanitize(&p.started)
        };
        let state = match s.state {
            'R' => "running",
            'S' => "sleeping",
            'D' => "waiting on I/O (uninterruptible)",
            'Z' => "zombie (exited, not yet collected)",
            'T' | 't' => "stopped",
            'I' => "idle",
            _ => "other",
        };
        vec![
            ("PID".into(), s.pid.to_string()),
            ("Parent".into(), format!("{}{parent}", s.ppid)),
            ("User".into(), sanitize(&p.user)),
            ("State".into(), state.into()),
            ("Started".into(), started),
            (
                "CPU".into(),
                p.cpu.map_or("…".into(), |c| format!("{c:.1}% of one core")),
            ),
            ("Memory".into(), crate::provider::perf::bytes(p.mem as f64)),
            ("Threads".into(), s.threads.to_string()),
            ("Command".into(), p.cmd.clone()),
        ]
    }

    /// Links that need permission to read: other users' processes say so instead.
    #[cfg(not(target_os = "macos"))]
    fn extra_details(&self, idx: usize) -> Vec<(String, String)> {
        let Some(p) = self.proc_opt(idx) else {
            return vec![];
        };
        let link = |what: &str| {
            fs::read_link(format!("/proc/{}/{what}", p.stat.pid))
                .map(|t| sanitize(&t.display().to_string()))
                .unwrap_or_else(|e| format!("({e})"))
        };
        let fds = fs::read_dir(format!("/proc/{}/fd", p.stat.pid))
            .map(|d| d.count().to_string())
            .unwrap_or_else(|e| format!("({e})"));
        vec![
            ("Program".into(), link("exe")),
            ("Folder".into(), link("cwd")),
            ("Open files".into(), fds),
        ]
    }

    #[cfg(target_os = "macos")]
    fn extra_details(&self, idx: usize) -> Vec<(String, String)> {
        let Some(p) = self.proc_opt(idx) else {
            return vec![];
        };
        let cwd = crate::caps::output_within(
            std::process::Command::new("lsof").args([
                "-a",
                "-p",
                &p.stat.pid.to_string(),
                "-d",
                "cwd",
                "-Fn",
            ]),
            Duration::from_secs(2),
        )
        .ok()
        .and_then(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .find_map(|l| l.strip_prefix('n'))
                .map(sanitize)
        })
        .unwrap_or_else(|| "(unavailable)".into());
        vec![("Folder".into(), cwd)]
    }

    fn refresh_every(&self) -> Option<Duration> {
        Some(Duration::from_secs(2))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stat_survives_a_name_with_parentheses_and_spaces() {
        let line = "4242 (evil) (x y) S 1 4242 4242 0 -1 4194560 100 0 0 0 7 3 0 0 20 0 5 0 123456 1000000 250 18446744073709551615";
        let s = parse_stat(line).unwrap();
        assert_eq!(s.pid, 4242);
        assert_eq!(s.comm, "evil) (x y");
        assert_eq!(s.state, 'S');
        assert_eq!(s.ppid, 1);
        assert_eq!(s.ticks, 10);
        assert_eq!(s.threads, 5);
        assert_eq!(s.start, 123456);
        assert_eq!(s.rss, 250);
    }

    fn proc_named(pid: u32, comm: &str) -> Proc {
        Proc {
            stat: Stat {
                pid,
                comm: comm.into(),
                state: 'S',
                ppid: 1,
                ticks: 0,
                threads: 1,
                start: 1,
                rss: 0,
            },
            uid: 1000,
            user: "me".into(),
            cmd: comm.into(),
            cpu: None,
            mem: 0,
            #[cfg(target_os = "macos")]
            started: String::new(),
        }
    }

    #[test]
    fn parses_macos_ps_line_with_full_path_and_args() {
        let line = "  4242     1   501 Ss    1.5  12345 Sun Dec 13 10:15:22 2026 /bin/sleep 60";
        let (st, uid, cpu, cmd, mem, lstart) = parse_macos_ps_line(line).unwrap();
        assert_eq!(st.pid, 4242);
        assert_eq!(st.ppid, 1);
        assert_eq!(st.comm, "sleep");
        assert_eq!(st.state, 'S');
        assert_eq!(uid, 501);
        assert!((cpu - 1.5).abs() < 0.01);
        assert_eq!(cmd, "/bin/sleep 60");
        assert_eq!(mem, 12345 * 1024);
        assert_eq!(lstart, "Sun Dec 13 10:15:22 2026");
        assert_ne!(st.start, 0);
        // Non-C locale shapes (4/6/7 tokens) fail closed instead of shifting `comm`.
        let ru_line = "  412 1 501 S 0.0 1000 четверг, 1 апреля 1976 г. 00:13:03 /System/Library/CoreServices/loginwindow.app/Contents/MacOS/loginwindow console";
        assert!(parse_macos_ps_line(ru_line).is_none());
        let he_line = "  412 1 501 S 0.0 1000 13 Dec 10:15 /bin/sleep";
        assert!(parse_macos_ps_line(he_line).is_none());
    }

    #[test]
    fn init_ancestors_and_ourselves_are_protected() {
        assert!(protected(&proc_named(1, "systemd"), &[]).is_some());
        assert!(protected(&proc_named(900, "sshd"), &[]).is_some());
        assert!(protected(&proc_named(std::process::id(), "x"), &[]).is_some());
        assert!(
            protected(&proc_named(777, "bash"), &[777]).is_some(),
            "our shell"
        );
        assert!(protected(&proc_named(778, "sleep"), &[777]).is_none());
    }

    #[test]
    fn a_reused_pid_is_not_the_same_process() {
        let me = std::process::id();
        let start = read_stat(me).unwrap().start;
        assert!(alive(me, start));
        // Same number, different start time: another process that got our old PID.
        assert!(!alive(me, start + 1), "would signal a stranger");
    }

    #[test]
    fn the_listing_sees_itself_and_protects_its_parent() {
        let p = ProcessesProvider::new().unwrap();
        let me = std::process::id();
        let mine = p.procs.iter().find(|q| q.stat.pid == me).expect("own pid");
        assert!(protected(mine, &p.ancestors).is_some());
        assert!(!p.ancestors.is_empty(), "the test runner is our parent");
        assert!(
            p.items.iter().any(|i| i.kind == ItemKind::Header && i.name.contains("░▒▓")),
            "expected grouped section headers in Processes"
        );
        // Every non-header row must map cleanly to a Proc via proc_at().
        for (idx, it) in p.items.iter().enumerate() {
            if it.kind == ItemKind::Header {
                assert!(p.proc_at(idx).is_err());
            } else {
                assert!(p.proc_at(idx).is_ok());
            }
        }
    }
}
