//! System services: systemd on Linux, launchd on macOS (start, restart, stop, enable/disable, logs).
//!
//! Lessons carried in (docs/research.md):
//! - Success is the unit's state afterwards (`is-active`/`is-enabled` on Linux, `launchctl print`
//!   on macOS), never the exit code. Never trust a bare exit code: verify live state after every action.
//! - Privilege, cheapest first: unprivileged / `--no-ask-password`, then `sudo -n` (cached sudo),
//!   and only then the user's terminal, where sudo asks for *their* password and they see the exact command.

use std::collections::HashMap;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use ratatui::layout::Constraint;

use crate::caps::output_within;
use crate::jobs::JobEnd;

use super::{
    ActionCtx, ActionDef, Column, Item, ItemKind, JobSpec, LISTING_CAP, Nav, Outcome, Provider,
    Source, TerminalRun, Verify, sanitize,
};

#[derive(Clone, Debug, PartialEq)]
pub struct Unit {
    /// Full unit name (`cron.service` on Linux, launchd label on macOS).
    pub name: String,
    /// launchd domain on macOS (`gui/501`, `user/501`, `system`); empty on Linux.
    pub domain: String,
    pub load: String,
    pub active: String,
    pub sub: String,
    pub description: String,
    /// From list-unit-files / print-disabled: enabled, disabled, static, masked, … Empty if unknown.
    pub boot: String,
}

impl Unit {
    fn short(&self) -> &str {
        self.name.strip_suffix(".service").unwrap_or(&self.name)
    }

    #[cfg(target_os = "macos")]
    fn launchd_target(&self) -> String {
        if self.domain.is_empty() {
            self.name.clone()
        } else {
            format!("{}/{}", self.domain, self.name)
        }
    }

    fn key(&self) -> String {
        if self.domain.is_empty() {
            self.name.clone()
        } else {
            format!("{}/{}", self.domain, self.name)
        }
    }

    fn rank(&self) -> u8 {
        match self.active.as_str() {
            "failed" => 0,
            "active" => 1,
            "activating" | "deactivating" | "reloading" | "refreshing" => 2,
            _ => 3,
        }
    }

    fn kind(&self) -> ItemKind {
        if self.load == "not-found" {
            return ItemKind::Dim;
        }
        match self.rank() {
            0 => ItemKind::Bad,
            1 => ItemKind::Ok,
            2 => ItemKind::Warn,
            _ => ItemKind::Dim,
        }
    }

    fn is_running(&self) -> bool {
        matches!(self.active.as_str(), "active" | "activating" | "reloading")
    }
}

/// `systemctl list-units --type=service --all --plain --no-legend`:
/// `name load active sub description…`. A failed unit may carry a leading `●`.
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub fn parse_list_units(stdout: &str) -> Vec<Unit> {
    stdout
        .lines()
        .filter_map(|line| {
            let mut rest = line.trim_start().trim_start_matches(['●', '*']);
            let mut field = || {
                rest = rest.trim_start();
                let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
                let (tok, tail) = rest.split_at(end);
                rest = tail;
                (!tok.is_empty()).then_some(tok)
            };
            let (name, load, active, sub) = (field()?, field()?, field()?, field()?);
            // Description is the rest of the line, internal spacing preserved.
            let description = rest.trim();
            name.ends_with(".service").then(|| Unit {
                name: name.into(),
                domain: String::new(),
                load: load.into(),
                active: active.into(),
                sub: sub.into(),
                description: description.into(),
                boot: String::new(),
            })
        })
        .collect()
}

/// `systemctl list-unit-files --type=service --no-legend --plain`: `name state [preset]`.
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub fn parse_unit_files(stdout: &str) -> HashMap<String, String> {
    stdout
        .lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            Some((it.next()?.to_string(), it.next()?.to_string()))
        })
        .collect()
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
fn systemctl_out(args: &[&str]) -> Result<String> {
    let mut cmd = Command::new("systemctl");
    cmd.args(args).args(["--no-pager"]).stdin(Stdio::null());
    let out = output_within(&mut cmd, Duration::from_secs(5)).context("run systemctl")?;
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
fn query(what: &str, unit: &str) -> String {
    systemctl_out(&[what, unit])
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verb {
    Start,
    Restart,
    Stop,
    Enable,
    Disable,
}

impl Verb {
    fn word(self) -> &'static str {
        match self {
            Verb::Start => "start",
            Verb::Restart => "restart",
            Verb::Stop => "stop",
            Verb::Enable => "enable",
            Verb::Disable => "disable",
        }
    }
}

/// What is true now, judged against what the verb was supposed to achieve.
///
/// `moved`: the unit left the inactive state since we acted (its InactiveExit timestamp
/// changed). Start and Restart need it: a cancelled restart leaves a running unit "active",
/// and a oneshot that never ran still reports `Result=success`. The state alone cannot tell
/// you anything happened when the state was already the target.
pub fn judge(
    verb: Verb,
    unit: &str,
    active: &str,
    enabled: &str,
    oneshot_ok: bool,
    moved: bool,
) -> Result<String> {
    let short = unit.strip_suffix(".service").unwrap_or(unit);
    match verb {
        Verb::Start | Verb::Restart if !moved => {
            bail!(
                "{short} did not {}: it is still {active} from before",
                verb.word()
            )
        }
        Verb::Start | Verb::Restart => match active {
            "active" | "activating" | "reloading" => Ok(format!("{short} is {active}")),
            // A oneshot that ran and exited cleanly is a successful start, not a failure.
            "inactive" if oneshot_ok => Ok(format!("{short} ran and exited (oneshot)")),
            _ => bail!("{short} is {active} after {}; see F4 Logs", verb.word()),
        },
        Verb::Stop => match active {
            "inactive" | "failed" => Ok(format!("{short} stopped ({active})")),
            _ => bail!("{short} is still {active} after stop"),
        },
        Verb::Enable if enabled == "enabled" => Ok(format!("{short} enabled at boot")),
        Verb::Disable if enabled == "disabled" => Ok(format!("{short} disabled at boot")),
        _ => bail!("{short} is {enabled} after {}", verb.word()),
    }
}

/// Monotonic µs of the last time the unit left `inactive`; 0 if it never has.
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn inactive_exit(unit: &str) -> u64 {
    systemctl_out(&[
        "show",
        unit,
        "-p",
        "InactiveExitTimestampMonotonic",
        "--value",
    ])
    .ok()
    .and_then(|s| s.trim().parse().ok())
    .unwrap_or(0)
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
fn verify(verb: Verb, unit: &str, before: u64) -> Result<String> {
    let active = query("is-active", unit);
    let enabled = query("is-enabled", unit);
    let moved = inactive_exit(unit) != before;
    let oneshot_ok = active == "inactive" && {
        let show = systemctl_out(&["show", unit, "-p", "Type,Result"]).unwrap_or_default();
        show.contains("Type=oneshot") && show.contains("Result=success")
    };
    judge(verb, unit, &active, &enabled, oneshot_ok, moved)
}

/// Try without a password prompt. `Ok(true)` if the command ran, `Ok(false)` if it needs one.
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn try_quiet(verb: Verb, unit: &str) -> Result<bool> {
    let attempts: [&[&str]; 2] = [
        &["systemctl", "--no-ask-password", verb.word(), unit],
        &["sudo", "-n", "systemctl", verb.word(), unit],
    ];
    for argv in attempts {
        let out = Command::new(argv[0])
            .args(&argv[1..])
            .stdin(Stdio::null())
            .output()
            .with_context(|| format!("run {}", argv[0]))?;
        if out.status.success() {
            return Ok(true);
        }
        let last_err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let needs_auth = last_err.contains("Access denied")
            || last_err.contains("interactive authentication")
            || last_err.contains("password is required");
        if !needs_auth {
            // A real failure (unit missing, start job failed): no point asking for a password.
            bail!(
                "{}",
                sanitize(last_err.lines().next().unwrap_or("systemctl failed"))
            );
        }
    }
    Ok(false)
}

/// Build grouped `ServicesSnapshot` (Failed -> Active -> Inactive) shared by systemd and launchd.
fn build_grouped_snapshot(mut units: Vec<Unit>) -> ServicesSnapshot {
    let truncated = units.len() > LISTING_CAP;
    units.truncate(LISTING_CAP);
    let mut grouped_units: Vec<Option<Unit>> = Vec::with_capacity(units.len() + 3);
    let mut items: Vec<Item> = Vec::with_capacity(units.len() + 3);
    let mut last_group: Option<&'static str> = None;
    for u in units {
        let grp = match u.rank() {
            0 => "Failed",
            1 => "Active",
            _ => "Inactive",
        };
        if last_group != Some(grp) {
            last_group = Some(grp);
            grouped_units.push(None);
            items.push(Item {
                key: format!("__hdr_{grp}__"),
                name: format!("░▒▓ {grp} ▓▒░"),
                cols: vec![String::new(); 3],
                kind: ItemKind::Header,
            });
        }
        items.push(Item {
            key: u.key(),
            name: sanitize(u.short()),
            cols: vec![sanitize(&u.active), sanitize(&u.sub), sanitize(&u.boot)],
            kind: u.kind(),
        });
        grouped_units.push(Some(u));
    }
    ServicesSnapshot {
        units: grouped_units,
        items,
        truncated,
        error: None,
    }
}

/// Parse macOS `launchctl list` (`PID\tStatus\tLabel`) into user-domain `Unit`s.
/// Skips transient GUI app tracking entries (`application.*`) and anonymous `0x*` jobs.
#[cfg(any(target_os = "macos", test))]
pub fn parse_launchctl_list(stdout: &str, domain: &str) -> Vec<Unit> {
    stdout
        .lines()
        .skip(1)
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let pid_tok = parts.next()?;
            let status_tok = parts.next()?;
            let label = parts.next()?;
            if label.starts_with("application.") || label.starts_with("0x") {
                return None;
            }
            let pid = pid_tok.parse::<u32>().ok().filter(|&p| p > 0);
            let exit_code = status_tok.parse::<i32>().ok().unwrap_or(0);
            let (active, sub, description) = if let Some(p) = pid {
                (
                    "active".into(),
                    "running".into(),
                    format!("user agent (PID {p})"),
                )
            } else if exit_code > 0 {
                (
                    "failed".into(),
                    format!("exit {exit_code}"),
                    format!("user agent (last exit {exit_code})"),
                )
            } else {
                ("inactive".into(), "loaded".into(), "user agent".into())
            };
            Some(Unit {
                name: label.into(),
                domain: domain.into(),
                load: "user".into(),
                active,
                sub,
                description,
                boot: "enabled".into(),
            })
        })
        .collect()
}

/// Parse the `services = { ... }` block of macOS `launchctl print system`.
#[cfg(any(target_os = "macos", test))]
pub fn parse_launchctl_print_system(stdout: &str) -> Vec<Unit> {
    let mut out = Vec::new();
    let mut in_services = false;
    for line in stdout.lines() {
        let t = line.trim();
        if !in_services {
            if t == "services = {" {
                in_services = true;
            }
            continue;
        }
        if t == "}" {
            break;
        }
        let mut parts = t.split_whitespace();
        let (Some(pid_tok), Some(status_tok), Some(label)) =
            (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if label.starts_with("application.") || label.starts_with("0x") {
            continue;
        }
        let pid = pid_tok.parse::<u32>().ok().filter(|&p| p > 0);
        let exit_code = status_tok.parse::<i32>().ok().unwrap_or(0);
        let (active, sub, description) = if let Some(p) = pid {
            (
                "active".into(),
                "running".into(),
                format!("system daemon (PID {p})"),
            )
        } else if exit_code > 0 {
            (
                "failed".into(),
                format!("exit {exit_code}"),
                format!("system daemon (last exit {exit_code})"),
            )
        } else {
            ("inactive".into(), "loaded".into(), "system daemon".into())
        };
        out.push(Unit {
            name: label.into(),
            domain: "system".into(),
            load: "system".into(),
            active,
            sub,
            description,
            boot: "enabled".into(),
        });
    }
    out
}

/// Parse `launchctl print-disabled <domain>` into `label -> "enabled" | "disabled"`.
#[cfg(any(target_os = "macos", test))]
pub fn parse_launchctl_disabled(stdout: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for line in stdout.lines() {
        let Some((lhs, rhs)) = line.split_once("=>") else {
            continue;
        };
        let label = lhs.trim().trim_matches('"');
        if label.is_empty() {
            continue;
        }
        let state = match rhs.trim() {
            "disabled" | "true" => "disabled",
            "enabled" | "false" => "enabled",
            _ => continue,
        };
        map.insert(label.to_string(), state.to_string());
    }
    map
}

/// Parse top-level `key = value` fields from `launchctl print <domain>/<label>`.
#[cfg(any(target_os = "macos", test))]
pub fn parse_launchctl_print_service(stdout: &str) -> HashMap<String, String> {
    let mut props = HashMap::new();
    let mut depth = 0usize;
    for line in stdout.lines() {
        let t = line.trim();
        if depth == 1
            && !t.ends_with('{')
            && let Some((k, v)) = t.split_once(" = ")
        {
            props.insert(k.trim().to_string(), v.trim().to_string());
        }
        if t.ends_with('{') {
            depth += 1;
        } else if t == "}" {
            depth = depth.saturating_sub(1);
        }
    }
    props
}

/// Build a safe macOS unified log predicate (`log show --predicate`) for a launchd service.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn macos_log_predicate(label: &str, program: Option<&str>) -> String {
    let esc = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
    let proc_name = program
        .and_then(|p| std::path::Path::new(p).file_name())
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .or_else(|| label.rsplit('.').next().filter(|s| !s.is_empty()))
        .unwrap_or(label);
    format!(
        "process == \"{}\" OR subsystem == \"{}\"",
        esc(proc_name),
        esc(label)
    )
}

#[cfg(target_os = "macos")]
fn launchctl_out(args: &[&str]) -> Result<String> {
    let mut cmd = Command::new("/bin/launchctl");
    cmd.args(args).stdin(Stdio::null());
    let out = output_within(&mut cmd, Duration::from_secs(5)).context("run launchctl")?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        bail!(
            "{}",
            sanitize(err.lines().next().unwrap_or("launchctl failed"))
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(target_os = "macos")]
fn macos_user_domain() -> String {
    // SAFETY: geteuid has no preconditions and cannot fail.
    let uid = unsafe { libc::geteuid() };
    let gui = format!("gui/{uid}");
    if launchctl_out(&["print-disabled", &gui]).is_ok() {
        gui
    } else {
        format!("user/{uid}")
    }
}

/// Resolve a launchd service label (or `domain/label`) to `(domain, full_target, properties)`.
#[cfg(target_os = "macos")]
pub(crate) fn macos_resolve_target(label: &str) -> Option<(String, String, HashMap<String, String>)> {
    if let Some((dom, _)) = label.rsplit_once('/') {
        let out = launchctl_out(&["print", label]).ok()?;
        return Some((
            dom.to_string(),
            label.to_string(),
            parse_launchctl_print_service(&out),
        ));
    }
    let user_dom = macos_user_domain();
    for dom in [user_dom.as_str(), "system"] {
        let target = format!("{dom}/{label}");
        if let Ok(out) = launchctl_out(&["print", &target]) {
            return Some((dom.to_string(), target, parse_launchctl_print_service(&out)));
        }
    }
    None
}

/// Live `(running, failed)` counts across user + system launchd services for the Dashboard.
#[cfg(target_os = "macos")]
pub(crate) fn macos_service_counts() -> Option<(usize, usize)> {
    let user_dom = macos_user_domain();
    let (user_res, sys_res) = std::thread::scope(|s| {
        let h1 = s.spawn(|| launchctl_out(&["list"]));
        let h2 = s.spawn(|| launchctl_out(&["print", "system"]));
        (
            h1.join().ok().and_then(Result::ok),
            h2.join().ok().and_then(Result::ok),
        )
    });
    if user_res.is_none() && sys_res.is_none() {
        return None;
    }
    let mut running = 0usize;
    let mut failed = 0usize;
    if let Some(u) = user_res {
        for svc in parse_launchctl_list(&u, &user_dom) {
            if svc.sub == "running" {
                running += 1;
            } else if svc.active == "failed" {
                failed += 1;
            }
        }
    }
    if let Some(sys) = sys_res {
        for svc in parse_launchctl_print_system(&sys) {
            if svc.sub == "running" {
                running += 1;
            } else if svc.active == "failed" {
                failed += 1;
            }
        }
    }
    Some((running, failed))
}

/// Read recent macOS unified log lines for a launchd service.
#[cfg(target_os = "macos")]
pub(crate) fn macos_read_service_logs(
    label: &str,
    program: Option<&str>,
    max_lines: usize,
    window: &str,
) -> Result<String> {
    let pred = macos_log_predicate(label, program);
    let mut cmd = Command::new("/usr/bin/log");
    cmd.args(["show", "--last", window, "--predicate", &pred, "--style", "compact"])
        .stdin(Stdio::null());
    let out = output_within(&mut cmd, Duration::from_secs(5)).context("run /usr/bin/log")?;
    let text = String::from_utf8_lossy(&out.stdout);
    let mut lines: Vec<&str> = text
        .lines()
        .skip_while(|l| l.starts_with("Filtering the log data") || l.starts_with("Timestamp"))
        .filter(|l| !l.trim().is_empty())
        .collect();
    if lines.len() > max_lines {
        lines = lines.split_off(lines.len() - max_lines);
    }
    Ok(lines.join("\n"))
}

#[cfg(target_os = "macos")]
fn macos_service_run_sig(target: &str) -> (u64, Option<u32>) {
    let Ok(out) = launchctl_out(&["print", target]) else {
        return (0, None);
    };
    let props = parse_launchctl_print_service(&out);
    let runs = props.get("runs").and_then(|v| v.parse().ok()).unwrap_or(0);
    let pid = props
        .get("pid")
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|&p| p > 0);
    (runs, pid)
}

#[cfg(target_os = "macos")]
fn macos_verify(verb: Verb, domain: &str, label: &str, target: &str, before: (u64, Option<u32>)) -> Result<String> {
    let props = launchctl_out(&["print", target])
        .map(|s| parse_launchctl_print_service(&s))
        .unwrap_or_default();
    let state = props.get("state").map(String::as_str).unwrap_or("");
    let runs = props.get("runs").and_then(|v| v.parse().ok()).unwrap_or(0);
    let pid = props
        .get("pid")
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|&p| p > 0);
    let active = if state == "running" || pid.is_some() {
        "active"
    } else {
        "inactive"
    };
    let enabled = launchctl_out(&["print-disabled", domain])
        .ok()
        .and_then(|s| parse_launchctl_disabled(&s).remove(label))
        .unwrap_or_else(|| "enabled".into());
    let moved = runs != before.0 || pid != before.1;
    let oneshot_ok = active == "inactive"
        && moved
        && props
            .get("last exit code")
            .and_then(|v| v.parse::<i32>().ok())
            .is_some_and(|c| c == 0);
    judge(verb, label, active, &enabled, oneshot_ok, moved)
}

#[cfg(target_os = "macos")]
fn macos_launchctl_verb_args(verb: Verb, target: &str) -> Vec<&str> {
    match verb {
        Verb::Start => vec!["kickstart", target],
        Verb::Restart => vec!["kickstart", "-k", target],
        Verb::Stop => vec!["kill", "SIGTERM", target],
        Verb::Enable => vec!["enable", target],
        Verb::Disable => vec!["disable", target],
    }
}

/// Try running `launchctl` without an interactive password prompt.
/// User domains (`gui/*`, `user/*`) run directly; `system` tries direct (if root) then `sudo -n`.
#[cfg(target_os = "macos")]
fn macos_try_quiet(verb: Verb, domain: &str, target: &str) -> Result<bool> {
    let args = macos_launchctl_verb_args(verb, target);
    // SAFETY: geteuid has no preconditions and cannot fail.
    let is_root = unsafe { libc::geteuid() } == 0;
    let needs_root = domain == "system" && !is_root;

    let mut attempts: Vec<(&str, Vec<&str>)> = Vec::new();
    if !needs_root {
        attempts.push(("/bin/launchctl", args.clone()));
    } else {
        let mut sudo_args = vec!["-n", "/bin/launchctl"];
        sudo_args.extend(args.iter().copied());
        attempts.push(("sudo", sudo_args));
    }

    for (bin, argv) in attempts {
        let out = Command::new(bin)
            .args(&argv)
            .stdin(Stdio::null())
            .output()
            .with_context(|| format!("run {bin}"))?;
        if out.status.success() {
            return Ok(true);
        }
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let needs_auth = err.contains("password is required")
            || err.contains("Operation not permitted")
            || err.contains("Permission denied")
            || err.contains("Could not find service") && needs_root;
        if !needs_auth {
            bail!(
                "{}",
                sanitize(err.lines().next().unwrap_or("launchctl failed"))
            );
        }
    }
    Ok(false)
}

#[cfg(target_os = "macos")]
fn macos_plist_log_path(plist_path: &str) -> Option<String> {
    let out = output_within(
        Command::new("/usr/bin/plutil").args(["-convert", "json", "-o", "-", plist_path]),
        Duration::from_secs(2),
    )
    .ok()?;
    if !out.status.success() {
        return None;
    }
    let val: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    for key in ["StandardErrorPath", "StandardOutPath"] {
        if let Some(p) = val.get(key).and_then(|v| v.as_str())
            && !p.is_empty()
            && std::path::Path::new(p).is_file()
        {
            return Some(p.to_string());
        }
    }
    None
}

struct ServicesSnapshot {
    units: Vec<Option<Unit>>,
    items: Vec<Item>,
    truncated: bool,
    error: Option<String>,
}

pub struct ServicesProvider {
    units: Vec<Option<Unit>>,
    items: Vec<Item>,
    truncated: bool,
    pending: Option<mpsc::Receiver<ServicesSnapshot>>,
    last_error: Option<String>,
    editor: String,
}

/// Where `systemctl edit` keeps a unit's override. Changes go here, never into the vendor's
/// unit file, so a package upgrade neither loses them nor fights them.
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub fn override_path(unit: &str) -> std::path::PathBuf {
    std::path::Path::new("/etc/systemd/system")
        .join(format!("{unit}.d"))
        .join("override.conf")
}

/// `systemctl edit` for `unit` with the person's editor, via sudo unless already root.
/// sudo resets the environment, so the editor goes through SYSTEMD_EDITOR on the command line.
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub fn edit_command(editor: &str, unit: &str, root: bool) -> String {
    let env = format!("SYSTEMD_EDITOR={}", super::shell_quote(editor));
    let cmd = format!("systemctl edit {}", super::shell_quote(unit));
    if root {
        format!("{env} {cmd}")
    } else {
        format!("sudo {env} {cmd}")
    }
}

impl ServicesProvider {
    pub fn new() -> Result<Self> {
        let loading_msg = if cfg!(target_os = "macos") {
            "Loading launchd services…"
        } else {
            "Loading systemd services…"
        };
        let mut p = Self {
            units: vec![],
            items: vec![Item {
                key: "loading".into(),
                name: loading_msg.into(),
                cols: vec!["fetching…".into(), String::new(), String::new()],
                kind: ItemKind::Dim,
            }],
            truncated: false,
            pending: None,
            last_error: None,
            editor: super::default_editor(),
        };
        p.spawn_refresh();
        Ok(p)
    }

    /// Run `systemctl list-units` and `systemctl list-unit-files` in parallel on a background
    /// thread so a slow systemd daemon never freezes the TUI thread.
    #[cfg(not(target_os = "macos"))]
    fn spawn_refresh(&mut self) {
        if self.pending.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.pending = Some(rx);
        std::thread::spawn(move || {
            let (listed_res, files_res) = std::thread::scope(|s| {
                let h1 = s.spawn(|| {
                    systemctl_out(&[
                        "list-units",
                        "--type=service",
                        "--all",
                        "--plain",
                        "--no-legend",
                    ])
                });
                let h2 = s.spawn(|| {
                    systemctl_out(&[
                        "list-unit-files",
                        "--type=service",
                        "--no-legend",
                        "--plain",
                    ])
                });
                (
                    h1.join()
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("systemctl list-units panicked"))),
                    h2.join().unwrap_or_else(|_| {
                        Err(anyhow::anyhow!("systemctl list-unit-files panicked"))
                    }),
                )
            });
            let snap = match (listed_res, files_res) {
                (Ok(listed), Ok(files_raw)) => {
                    let files = parse_unit_files(&files_raw);
                    let mut units = parse_list_units(&listed);
                    let loaded: std::collections::HashSet<String> =
                        units.iter().map(|u| u.name.clone()).collect();
                    for (name, state) in &files {
                        if !loaded.contains(name) && !name.contains("@.") {
                            units.push(Unit {
                                name: name.clone(),
                                domain: String::new(),
                                load: "unloaded".into(),
                                active: "inactive".into(),
                                sub: "dead".into(),
                                description: String::new(),
                                boot: state.clone(),
                            });
                        }
                    }
                    for u in &mut units {
                        let template = u
                            .name
                            .split_once('@')
                            .map(|(prefix, _)| format!("{prefix}@.service"));
                        if let Some(state) = files
                            .get(&u.name)
                            .or_else(|| template.and_then(|t| files.get(&t)))
                        {
                            u.boot = state.clone();
                        }
                    }
                    units.sort_by(|a, b| a.rank().cmp(&b.rank()).then_with(|| a.name.cmp(&b.name)));
                    build_grouped_snapshot(units)
                }
                (Err(e), _) | (_, Err(e)) => ServicesSnapshot {
                    units: vec![],
                    items: vec![],
                    truncated: false,
                    error: Some(e.to_string()),
                },
            };
            let _ = tx.send(snap);
        });
    }

    /// Query macOS `launchd` user LaunchAgents + system LaunchDaemons + disabled states in parallel.
    #[cfg(target_os = "macos")]
    fn spawn_refresh(&mut self) {
        if self.pending.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.pending = Some(rx);
        std::thread::spawn(move || {
            let user_dom = macos_user_domain();
            let (user_res, sys_res, user_dis, sys_dis) = std::thread::scope(|s| {
                let h1 = s.spawn(|| launchctl_out(&["list"]));
                let h2 = s.spawn(|| launchctl_out(&["print", "system"]));
                let h3 = s.spawn(|| launchctl_out(&["print-disabled", &user_dom]));
                let h4 = s.spawn(|| launchctl_out(&["print-disabled", "system"]));
                (
                    h1.join()
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("launchctl list panicked"))),
                    h2.join()
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("launchctl print system panicked"))),
                    h3.join().ok().and_then(Result::ok).unwrap_or_default(),
                    h4.join().ok().and_then(Result::ok).unwrap_or_default(),
                )
            });

            let snap = match (user_res, sys_res) {
                (Err(e1), Err(_)) => ServicesSnapshot {
                    units: vec![],
                    items: vec![],
                    truncated: false,
                    error: Some(e1.to_string()),
                },
                (user_ok, sys_ok) => {
                    let user_disabled = parse_launchctl_disabled(&user_dis);
                    let sys_disabled = parse_launchctl_disabled(&sys_dis);
                    let mut units = Vec::new();
                    if let Ok(raw) = user_ok {
                        for mut u in parse_launchctl_list(&raw, &user_dom) {
                            if let Some(st) = user_disabled.get(&u.name) {
                                u.boot = st.clone();
                            }
                            units.push(u);
                        }
                    }
                    if let Ok(raw) = sys_ok {
                        for mut u in parse_launchctl_print_system(&raw) {
                            if let Some(st) = sys_disabled.get(&u.name) {
                                u.boot = st.clone();
                            }
                            units.push(u);
                        }
                    }
                    // Group by Failed -> Active -> Inactive, putting third-party/user services
                    // (e.g. homebrew.*, com.docker.*) ahead of built-in com.apple.* daemons.
                    units.sort_by(|a, b| {
                        a.rank()
                            .cmp(&b.rank())
                            .then_with(|| {
                                a.name
                                    .starts_with("com.apple.")
                                    .cmp(&b.name.starts_with("com.apple."))
                            })
                            .then_with(|| a.name.cmp(&b.name))
                            .then_with(|| a.domain.cmp(&b.domain))
                    });
                    build_grouped_snapshot(units)
                }
            };
            let _ = tx.send(snap);
        });
    }

    fn unit(&self, idx: usize) -> Result<&Unit> {
        self.units
            .get(idx)
            .and_then(|u| u.as_ref())
            .context("nothing selected")
    }

    /// A start can take as long as the unit's startup, so it runs as a job. The quiet path
    /// runs on the worker; if it needs a password, the job hands back to the terminal, and
    /// the same verification runs either way.
    #[cfg(not(target_os = "macos"))]
    fn act(&mut self, verb: Verb, idx: usize) -> Result<Outcome> {
        let u = self.unit(idx)?;
        let unit = u.name.clone();
        let label = format!("{} {}", verb.word(), u.short());
        Ok(Outcome::Job(JobSpec::new(
            label,
            Some(unit.clone()),
            move |_ctx| {
                let before = inactive_exit(&unit);
                if try_quiet(verb, &unit)? {
                    return verify(verb, &unit, before).map(JobEnd::Done);
                }
                let cmd = format!("sudo systemctl {} '{}'", verb.word(), unit);
                let verify: Verify = Box::new(move || verify(verb, &unit, before));
                Ok(JobEnd::Terminal(TerminalRun::new(cmd, "/").verify(verify)))
            },
        )))
    }

    #[cfg(target_os = "macos")]
    fn act(&mut self, verb: Verb, idx: usize) -> Result<Outcome> {
        let u = self.unit(idx)?;
        let unit_label = u.name.clone();
        let domain = u.domain.clone();
        let target = u.launchd_target();
        let job_label = format!("{} {}", verb.word(), u.short());
        Ok(Outcome::Job(JobSpec::new(
            job_label,
            Some(target.clone()),
            move |_ctx| {
                let before = macos_service_run_sig(&target);
                if macos_try_quiet(verb, &domain, &target)? {
                    return macos_verify(verb, &domain, &unit_label, &target, before)
                        .map(JobEnd::Done);
                }
                let args = macos_launchctl_verb_args(verb, &target);
                let quoted_args: Vec<String> =
                    args.iter().map(|a| super::shell_quote(a)).collect();
                let cmd = format!("sudo /bin/launchctl {}", quoted_args.join(" "));
                let verify: Verify =
                    Box::new(move || macos_verify(verb, &domain, &unit_label, &target, before));
                Ok(JobEnd::Terminal(TerminalRun::new(cmd, "/").verify(verify)))
            },
        )))
    }

    #[cfg(not(target_os = "macos"))]
    fn logs(&self, idx: usize) -> Result<Outcome> {
        let unit = self.unit(idx)?.name.clone();
        Ok(Outcome::RunInTerminal(
            TerminalRun::new(
                format!("journalctl -u {} -e", super::shell_quote(&unit)),
                "/",
            )
            .full_screen(),
        ))
    }

    #[cfg(target_os = "macos")]
    fn logs(&self, idx: usize) -> Result<Outcome> {
        let u = self.unit(idx)?;
        let target = u.launchd_target();
        let props = launchctl_out(&["print", &target])
            .map(|s| parse_launchctl_print_service(&s))
            .unwrap_or_default();
        if let Some(plist) = props.get("path")
            && let Some(log_file) = macos_plist_log_path(plist)
        {
            return Ok(Outcome::RunInTerminal(
                TerminalRun::new(
                    format!("less +G {}", super::shell_quote(&log_file)),
                    "/",
                )
                .full_screen(),
            ));
        }
        let pred = macos_log_predicate(&u.name, props.get("program").map(String::as_str));
        let cmd = format!(
            "/usr/bin/log show --last 1h --predicate {} --style compact | less +G",
            super::shell_quote(&pred)
        );
        Ok(Outcome::RunInTerminal(
            TerminalRun::new(cmd, "/").full_screen(),
        ))
    }

    /// The verdict reads the override file afterwards: saved, removed, or untouched.
    #[cfg(not(target_os = "macos"))]
    fn edit(&self, idx: usize) -> Result<Outcome> {
        let u = self.unit(idx)?;
        let (unit, running) = (u.name.clone(), u.is_running());
        // SAFETY: geteuid has no preconditions and cannot fail.
        let root = unsafe { libc::geteuid() } == 0;
        let path = override_path(&unit);
        let before = super::fingerprint(&path);
        let verify: Verify = Box::new(move || {
            let shown = sanitize(&unit);
            Ok(match (before, super::fingerprint(&path)) {
                (b, a) if b == a => format!("{shown}: no change"),
                (Some(_), None) => format!("{shown}: override removed"),
                _ if running => format!(
                    "{shown}: override saved to {}; F6 Restart to apply",
                    path.display()
                ),
                _ => format!("{shown}: override saved; applies at next start"),
            })
        });
        Ok(Outcome::RunInTerminal(
            TerminalRun::new(edit_command(&self.editor, &u.name, root), "/")
                .verify(verify)
                .full_screen(),
        ))
    }

    #[cfg(target_os = "macos")]
    fn edit(&self, idx: usize) -> Result<Outcome> {
        let u = self.unit(idx)?;
        let (unit, running, target) = (u.name.clone(), u.is_running(), u.launchd_target());
        let props = launchctl_out(&["print", &target])
            .map(|s| parse_launchctl_print_service(&s))
            .unwrap_or_default();
        let plist = props
            .get("path")
            .filter(|p| !p.is_empty())
            .cloned()
            .with_context(|| format!("no plist path reported for {}", sanitize(&unit)))?;
        if plist.starts_with("/System/") {
            bail!(
                "{} is a SIP-protected system plist (read-only)",
                sanitize(&plist)
            );
        }
        let path = std::path::PathBuf::from(&plist);
        if !path.is_file() {
            bail!("plist file not found: {}", sanitize(&plist));
        }
        // SAFETY: geteuid has no preconditions and cannot fail.
        let root = unsafe { libc::geteuid() } == 0;
        let needs_sudo = !root && plist.starts_with("/Library/");
        let cmd = if needs_sudo {
            format!("sudo {} {}", self.editor, super::shell_quote(&plist))
        } else {
            format!("{} {}", self.editor, super::shell_quote(&plist))
        };
        let before = super::fingerprint(&path);
        let verify: Verify = Box::new(move || {
            let shown = sanitize(&unit);
            Ok(match (before, super::fingerprint(&path)) {
                (b, a) if b == a => format!("{shown}: no change"),
                (Some(_), None) => format!("{shown}: plist removed"),
                _ if running => format!(
                    "{shown}: plist saved ({}); F6 Restart to apply",
                    path.display()
                ),
                _ => format!("{shown}: plist saved; applies at next start"),
            })
        });
        Ok(Outcome::RunInTerminal(
            TerminalRun::new(cmd, "/").verify(verify).full_screen(),
        ))
    }
}

impl Provider for ServicesProvider {
    fn source(&self) -> Source {
        Source::Services
    }

    fn title(&self) -> String {
        // `active` includes oneshots that ran and exited; running means a live process.
        let running = self
            .units
            .iter()
            .flatten()
            .filter(|u| u.sub == "running")
            .count();
        let failed = self
            .units
            .iter()
            .flatten()
            .filter(|u| u.active == "failed")
            .count();
        let mut t = format!("Services: {running} running");
        if failed > 0 {
            t.push_str(&format!(", {failed} failed"));
        }
        t
    }

    fn columns(&self) -> Vec<Column> {
        vec![
            Column::new("Unit", Constraint::Fill(1)),
            Column::new("State", Constraint::Length(10)),
            Column::new("Sub", Constraint::Length(8)),
            Column::new("Boot", Constraint::Length(9)),
        ]
    }

    fn items(&self) -> &[Item] {
        &self.items
    }

    fn refresh(&mut self) -> Result<()> {
        self.spawn_refresh();
        Ok(())
    }

    fn poll(&mut self) -> bool {
        let Some(rx) = &self.pending else {
            return false;
        };
        match rx.try_recv() {
            Ok(snap) => {
                self.pending = None;
                if let Some(err) = snap.error {
                    self.last_error = Some(err);
                    if self.units.is_empty() {
                        self.items.clear();
                    }
                } else {
                    self.last_error = None;
                    self.units = snap.units;
                    self.items = snap.items;
                    self.truncated = snap.truncated;
                }
                true
            }
            Err(mpsc::TryRecvError::Empty) => false,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.pending = None;
                false
            }
        }
    }

    fn loading(&self) -> bool {
        self.pending.is_some()
    }

    fn status(&self, idx: usize) -> String {
        if let Some(err) = &self.last_error {
            let mgr = if cfg!(target_os = "macos") {
                "launchctl"
            } else {
                "systemctl"
            };
            return format!("{mgr} error: {}", sanitize(err));
        }
        if self.units.is_empty() && self.pending.is_some() {
            return if cfg!(target_os = "macos") {
                "Loading launchd services in background…".into()
            } else {
                "Loading systemd services in background…".into()
            };
        }
        let mut s = match self.units.get(idx).and_then(|u| u.as_ref()) {
            Some(u) if !u.description.is_empty() => sanitize(&u.description),
            Some(u) => sanitize(&u.name),
            None => "No services".into(),
        };
        if self.truncated {
            s.push_str(&format!("  [listing cut at {LISTING_CAP}]"));
        }
        s
    }

    fn activate(&mut self, idx: usize) -> Result<Nav> {
        if self.units.is_empty() {
            return Ok(Nav::Stay);
        }
        self.logs(idx).map(Nav::Outcome)
    }

    fn action(&self, key: u8, idx: usize) -> Option<ActionDef> {
        let u = self.units.get(idx).and_then(|u| u.as_ref());
        let running = u.is_some_and(Unit::is_running);
        let none = u.is_none();
        let missing = u.is_some_and(|u| u.load == "not-found");
        const MISSING: &str = "unit file not found";
        Some(match key {
            4 => ActionDef::new("Edit")
                .withheld_if(missing, MISSING)
                .withheld_if(
                    u.is_some_and(|u| u.boot == "masked"),
                    "masked; unmask it first",
                )
                .withheld_if(none, "nothing selected"),
            5 => ActionDef::new("Start")
                .withheld_if(missing, MISSING)
                .withheld_if(none || running, "already running"),
            // Restart is recovery: constructive, never arms.
            6 => ActionDef::new("Restart")
                .withheld_if(missing, MISSING)
                .withheld_if(none, "nothing selected"),
            7 => ActionDef::new("Stop")
                .destructive()
                .withheld_if(!running, "not running"),
            8 => match u.map(|u| u.boot.as_str()) {
                Some("enabled") => ActionDef::new("Disable").destructive(),
                Some("disabled") => ActionDef::new("Enable"),
                _ => ActionDef::new("Enable")
                    .withheld_if(true, "only enabled/disabled units can change"),
            },
            _ => return None,
        })
    }

    fn perform(&mut self, key: u8, idx: usize, _ctx: &ActionCtx) -> Result<Outcome> {
        match key {
            4 => self.edit(idx),
            5 => self.act(Verb::Start, idx),
            6 => self.act(Verb::Restart, idx),
            7 => self.act(Verb::Stop, idx),
            8 => {
                let verb = if self.unit(idx)?.boot == "enabled" {
                    Verb::Disable
                } else {
                    Verb::Enable
                };
                self.act(verb, idx)
            }
            _ => bail!("F{key} does nothing here"),
        }
    }

    fn details(&self, idx: usize) -> Vec<(String, String)> {
        let Some(u) = self.units.get(idx).and_then(|u| u.as_ref()) else {
            return vec![];
        };
        let mut rows = vec![("Unit".into(), sanitize(&u.name))];
        if !u.domain.is_empty() {
            rows.push(("Domain".into(), sanitize(&u.domain)));
        }
        rows.push(("Description".into(), sanitize(&u.description)));
        rows.push((
            "State".into(),
            format!("{} ({})", sanitize(&u.active), sanitize(&u.sub)),
        ));
        rows.push(("Boot".into(), sanitize(&u.boot)));
        rows.push(("Load".into(), sanitize(&u.load)));
        rows
    }

    #[cfg(not(target_os = "macos"))]
    fn extra_details(&self, idx: usize) -> Vec<(String, String)> {
        let Some(u) = self.units.get(idx).and_then(|u| u.as_ref()) else {
            return vec![];
        };
        let mut rows = Vec::new();
        let show = systemctl_out(&[
            "show",
            &u.name,
            "-p",
            "MainPID,ActiveEnterTimestamp,FragmentPath,Restart,MemoryCurrent,Result",
        ])
        .unwrap_or_default();
        for line in show.lines() {
            if let Some((k, v)) = line.split_once('=')
                && !v.is_empty()
                && v != "[not set]"
                && v != "0"
            {
                let v = match (k, v.parse::<u64>()) {
                    ("MemoryCurrent", Ok(b)) => format!("{:.1} MiB", b as f64 / 1048576.0),
                    _ => sanitize(v),
                };
                rows.push((k.to_string(), v));
            }
        }
        let journal = Command::new("journalctl")
            .args(["-u", &u.name, "-n", "12", "--no-pager", "-o", "short", "-q"])
            .stdin(Stdio::null())
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
        let lines: Vec<&str> = journal.lines().collect();
        if lines.is_empty() {
            rows.push((
                "Journal".into(),
                "(empty, or no permission to read it)".into(),
            ));
        }
        for (i, l) in lines.iter().enumerate() {
            rows.push((
                if i == 0 {
                    "Journal".into()
                } else {
                    String::new()
                },
                sanitize(l),
            ));
        }
        rows
    }

    #[cfg(target_os = "macos")]
    fn extra_details(&self, idx: usize) -> Vec<(String, String)> {
        let Some(u) = self.units.get(idx).and_then(|u| u.as_ref()) else {
            return vec![];
        };
        let mut rows = Vec::new();
        let target = u.launchd_target();
        let props = launchctl_out(&["print", &target])
            .map(|s| parse_launchctl_print_service(&s))
            .unwrap_or_default();
        for (key, label) in [
            ("type", "Type"),
            ("pid", "PID"),
            ("runs", "Runs"),
            ("last exit code", "Last Exit"),
            ("path", "Plist"),
            ("program", "Program"),
            ("bundle id", "Bundle ID"),
        ] {
            if let Some(val) = props.get(key)
                && !val.is_empty()
                && val != "(never exited)"
            {
                rows.push((label.to_string(), sanitize(val)));
            }
        }
        let log_text = macos_read_service_logs(
            &u.name,
            props.get("program").map(String::as_str),
            12,
            "30m",
        )
        .unwrap_or_default();
        let lines: Vec<&str> = log_text.lines().collect();
        if lines.is_empty() {
            rows.push((
                "Logs".into(),
                "(no recent unified log entries in the last 30m)".into(),
            ));
        }
        for (i, l) in lines.iter().enumerate() {
            rows.push((
                if i == 0 { "Logs".into() } else { String::new() },
                sanitize(l),
            ));
        }
        rows
    }

    fn configure(&mut self, config: &crate::config::Config) -> bool {
        self.editor = config.resolved_editor().0;
        false
    }

    fn refresh_every(&self) -> Option<Duration> {
        Some(Duration::from_secs(3))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edit_goes_through_an_override_with_the_persons_editor() {
        assert_eq!(
            override_path("cron.service"),
            std::path::Path::new("/etc/systemd/system/cron.service.d/override.conf")
        );
        assert_eq!(
            edit_command("code --wait", "a'b.service", false),
            r"sudo SYSTEMD_EDITOR='code --wait' systemctl edit 'a'\''b.service'"
        );
        assert!(!edit_command("vim", "x.service", true).starts_with("sudo"));
    }

    const LIST: &str = "\
apparmor.service                            loaded    inactive   dead         Load AppArmor profiles
● broken.service                            loaded    failed     failed       Something  that   broke
cron.service                                loaded    active     running      Regular background program processing daemon
deadline.service                            loaded    inactive   dead         Not dead in the name
not-a-service.socket                        loaded    active     listening    Socket
";

    #[test]
    fn parses_units_keeping_the_description_whole() {
        let u = parse_list_units(LIST);
        assert_eq!(u.len(), 4, "sockets are dropped");
        assert_eq!(u[3].description, "Not dead in the name");
        assert_eq!(u[1].name, "broken.service");
        assert_eq!(u[1].active, "failed");
        assert_eq!(u[1].description, "Something  that   broke");
        assert_eq!(
            u[2].description,
            "Regular background program processing daemon"
        );
    }

    #[test]
    fn parses_unit_files() {
        let f = parse_unit_files("apparmor.service   enabled  enabled\nfoo@.service static -\n");
        assert_eq!(f["apparmor.service"], "enabled");
        assert_eq!(f["foo@.service"], "static");
    }

    #[test]
    fn judgement_is_by_state_not_by_exit_code() {
        let j = |verb, active, oneshot_ok, moved| {
            judge(verb, "x.service", active, "enabled", oneshot_ok, moved).is_ok()
        };
        assert!(j(Verb::Start, "active", false, true));
        assert!(!j(Verb::Start, "failed", false, true));
        assert!(!j(Verb::Start, "inactive", false, true));
        assert!(j(Verb::Start, "inactive", true, true), "oneshot that ran");
        assert!(!j(Verb::Stop, "active", false, false));
        assert!(j(Verb::Stop, "inactive", false, false));
        assert!(!j(Verb::Disable, "active", false, false));
        assert!(j(Verb::Enable, "active", false, false));
    }

    /// Found by cancelling sudo in the real binary: a never-run oneshot reports
    /// Result=success, and a cancelled restart leaves a running unit "active".
    #[test]
    fn a_target_state_that_was_already_true_is_not_success() {
        let j = |verb, active, oneshot_ok| {
            judge(verb, "x.service", active, "enabled", oneshot_ok, false).is_ok()
        };
        assert!(!j(Verb::Start, "inactive", true), "cancelled oneshot start");
        assert!(!j(Verb::Restart, "active", false), "cancelled restart");
    }

    #[test]
    fn keys_follow_the_selected_units_state() {
        let mut p = ServicesProvider {
            units: parse_list_units(LIST).into_iter().map(Some).collect(),
            items: vec![],
            truncated: false,
            pending: None,
            last_error: None,
            editor: "vi".into(),
        };
        p.units[2].as_mut().unwrap().boot = "enabled".into(); // cron, running
        p.units[0].as_mut().unwrap().boot = "static".into(); // apparmor, dead
        assert!(
            p.action(5, 2).unwrap().withheld.is_some(),
            "no Start on a running unit"
        );
        assert!(p.action(7, 2).unwrap().withheld.is_none());
        assert_eq!(p.action(8, 2).unwrap().label, "Disable");
        assert!(
            p.action(7, 0).unwrap().withheld.is_some(),
            "no Stop on a dead unit"
        );
        assert!(
            p.action(8, 0).unwrap().withheld.is_some(),
            "static cannot be toggled"
        );
        p.units[0].as_mut().unwrap().load = "not-found".into();
        assert_eq!(
            p.action(5, 0).unwrap().withheld,
            Some("unit file not found")
        );
    }

    #[test]
    fn parses_macos_launchctl_list_system_disabled_and_print() {
        let list = "\
PID\tStatus\tLabel
542\t0\tcom.apple.Finder
-\t78\thomebrew.mxcl.redis
-\t0\tcom.apple.quicklook
813\t0\tapplication.com.apple.Terminal.12345
-\t-15\tcom.example.stopped
";
        let units = parse_launchctl_list(list, "gui/501");
        assert_eq!(units.len(), 4, "transient application.* entries are skipped");
        assert_eq!(units[0].name, "com.apple.Finder");
        assert_eq!(units[0].active, "active");
        assert_eq!(units[0].sub, "running");
        assert_eq!(units[0].domain, "gui/501");
        assert_eq!(units[1].name, "homebrew.mxcl.redis");
        assert_eq!(units[1].active, "failed");
        assert_eq!(units[1].sub, "exit 78");
        assert_eq!(units[2].active, "inactive");
        assert_eq!(units[3].active, "inactive", "negative signal exit is not failed");

        let sys = "\
system = {
\tservices = {
\t\t     105      - \tcom.apple.fseventsd
\t\t       0      1 \tcom.example.broken
\t\t       0      0 \tcom.apple.wifiFirmwareLoader
\t}
\tattractive services = {
\t\tcom.apple.IDSBlastDoorService
\t}
}
";
        let sys_units = parse_launchctl_print_system(sys);
        assert_eq!(sys_units.len(), 3);
        assert_eq!(sys_units[0].name, "com.apple.fseventsd");
        assert_eq!(sys_units[0].active, "active");
        assert_eq!(sys_units[0].domain, "system");
        assert_eq!(sys_units[1].name, "com.example.broken");
        assert_eq!(sys_units[1].active, "failed");
        assert_eq!(sys_units[1].sub, "exit 1");
        assert_eq!(sys_units[2].active, "inactive");

        let disabled = "\
\tdisabled services = {
\t\t\"com.apple.Siri.agent\" => enabled
\t\t\"com.apple.ftpd\" => disabled
\t\t\"legacy.disabled\" => true
\t\t\"legacy.enabled\" => false
\t}
";
        let dmap = parse_launchctl_disabled(disabled);
        assert_eq!(dmap["com.apple.Siri.agent"], "enabled");
        assert_eq!(dmap["com.apple.ftpd"], "disabled");
        assert_eq!(dmap["legacy.disabled"], "disabled");
        assert_eq!(dmap["legacy.enabled"], "enabled");

        let svc_print = "\
gui/501/com.apple.Finder = {
\tpath = /System/Library/LaunchAgents/com.apple.Finder.plist
\ttype = LaunchAgent
\tstate = running
\tprogram = /System/Library/CoreServices/Finder.app/Contents/MacOS/Finder
\tenvironment = {
\t\tstate = ignored_nested
\t}
\truns = 3
\tpid = 542
}
";
        let props = parse_launchctl_print_service(svc_print);
        assert_eq!(props["state"], "running");
        assert_eq!(props["pid"], "542");
        assert_eq!(props["runs"], "3");
        assert_eq!(props["type"], "LaunchAgent");
        assert_eq!(
            macos_log_predicate("com.apple.Finder", props.get("program").map(String::as_str)),
            "process == \"Finder\" OR subsystem == \"com.apple.Finder\""
        );
    }
}
