//! systemd services: start, restart, stop, enable/disable, logs.
//!
//! Lessons carried in (docs/research.md):
//! - Success is the unit's state afterwards (`is-active`, `is-enabled`), never the exit code.
//!   Never trust a bare exit code: verify live unit state after every action.
//! - Privilege, cheapest first: `systemctl --no-ask-password` (root, or polkit allows it),
//!   then `sudo -n` (cached sudo), and only then the user's terminal, where sudo asks for
//!   *their* password and they see the exact command.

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
    /// Full unit name, `cron.service`. Used for every command.
    pub name: String,
    pub load: String,
    pub active: String,
    pub sub: String,
    pub description: String,
    /// From list-unit-files: enabled, disabled, static, masked, … Empty if unknown.
    pub boot: String,
}

impl Unit {
    fn short(&self) -> &str {
        self.name.strip_suffix(".service").unwrap_or(&self.name)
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
pub fn parse_unit_files(stdout: &str) -> HashMap<String, String> {
    stdout
        .lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            Some((it.next()?.to_string(), it.next()?.to_string()))
        })
        .collect()
}

fn systemctl_out(args: &[&str]) -> Result<String> {
    let mut cmd = Command::new("systemctl");
    cmd.args(args).args(["--no-pager"]).stdin(Stdio::null());
    let out = output_within(&mut cmd, Duration::from_secs(5)).context("run systemctl")?;
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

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
pub fn override_path(unit: &str) -> std::path::PathBuf {
    std::path::Path::new("/etc/systemd/system")
        .join(format!("{unit}.d"))
        .join("override.conf")
}

/// `systemctl edit` for `unit` with the person's editor, via sudo unless already root.
/// sudo resets the environment, so the editor goes through SYSTEMD_EDITOR on the command line.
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
        let mut p = Self {
            units: vec![],
            items: vec![Item {
                key: "loading".into(),
                name: "Loading systemd services…".into(),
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
                            key: u.name.clone(),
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

    fn unit(&self, idx: usize) -> Result<&Unit> {
        self.units
            .get(idx)
            .and_then(|u| u.as_ref())
            .context("nothing selected")
    }

    /// A start can take as long as the unit's startup, so it runs as a job. The quiet path
    /// runs on the worker; if it needs a password, the job hands back to the terminal, and
    /// the same verification runs either way.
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

    /// The verdict reads the override file afterwards: saved, removed, or untouched.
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
            return format!("systemctl error: {}", sanitize(err));
        }
        if self.units.is_empty() && self.pending.is_some() {
            return "Loading systemd services in background…".into();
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
        vec![
            ("Unit".into(), sanitize(&u.name)),
            ("Description".into(), sanitize(&u.description)),
            (
                "State".into(),
                format!("{} ({})", sanitize(&u.active), sanitize(&u.sub)),
            ),
            ("Boot".into(), sanitize(&u.boot)),
            ("Load".into(), sanitize(&u.load)),
        ]
    }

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
}
