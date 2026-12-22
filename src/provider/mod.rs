//! A Provider is whatever a panel is showing: files, installed apps, later services, processes,
//! containers, remote hosts. The shell (menu bar, panels, command line, F-key bar) never changes;
//! the provider supplies the rows, the columns and the meaning of F3–F8.

pub mod agent;
pub mod apps;
pub mod containers;
pub mod dashboard;
pub mod files;
pub mod find;
pub mod jobs_panel;
pub mod kube;
pub mod network;
pub mod perf;
pub mod processes;
pub mod services;
pub mod winhost;

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;
use ratatui::layout::Constraint;

pub use crate::jobs::{JobSpec, TerminalRun, Verify};

/// Every listing is capped, and says so when truncated.
pub const LISTING_CAP: usize = 10_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Dashboard,
    Files,
    Jobs,
    Network,
    Apps,
    Services,
    Containers,
    Kubernetes,
    Processes,
    Performance,
    Agent,
    /// Search panel (`Ctrl+F` or `F2 → Search`).
    Find,
}

impl Source {
    pub const ALL: [Source; 12] = [
        Source::Agent,
        Source::Apps,
        Source::Containers,
        Source::Dashboard,
        Source::Files,
        Source::Jobs,
        Source::Kubernetes,
        Source::Network,
        Source::Performance,
        Source::Processes,
        Source::Find,
        Source::Services,
    ];

    /// The capability this source cannot work without, if any.
    pub fn needs(self, caps: &crate::caps::Caps) -> Option<&crate::caps::Cap> {
        match self {
            Source::Services => Some(&caps.systemd),
            Source::Containers => Some(&caps.docker),
            Source::Kubernetes => Some(&caps.k8s),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Source::Dashboard => "Dashboard",
            Source::Files => "Files",
            Source::Jobs => "Jobs",
            Source::Network => "Network",
            Source::Apps => "Applications",
            Source::Services => "Services",
            Source::Containers => "Containers",
            Source::Kubernetes => "Kubernetes",
            Source::Processes => "Processes",
            Source::Performance => "Performance",
            Source::Agent => "Agent",
            Source::Find => "Search",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ItemKind {
    Up,
    Dir,
    File,
    Exec,
    Link,
    App,
    Dim,
    /// Semantic state (services, later processes, containers, hosts).
    Ok,
    Warn,
    Bad,
    /// A section title (`░▒▓ CPU ▓▒░`), not an item: the cursor steps over it.
    Header,
}

#[derive(Clone, Debug)]
pub struct Item {
    /// Stable identity across refreshes (file name, desktop id, unit name). The cursor and
    /// busy rows follow this, not the row number, so a list that changes under you does not
    /// move your selection onto something else.
    pub key: String,
    /// Already sanitised for the terminal (see `sanitize`).
    pub name: String,
    /// Remaining columns, after the name.
    pub cols: Vec<String>,
    pub kind: ItemKind,
}

pub struct Column {
    pub title: &'static str,
    pub width: Constraint,
    /// Right-align cells (numbers).
    pub right: bool,
    /// The cell is a meter (█▌…): colour it along its length, green → yellow → red.
    pub gauge: bool,
}

impl Column {
    pub const fn new(title: &'static str, width: Constraint) -> Self {
        Self {
            title,
            width,
            right: false,
            gauge: false,
        }
    }
    pub const fn gauge(mut self) -> Self {
        self.gauge = true;
        self
    }
    pub const fn right(mut self) -> Self {
        self.right = true;
        self
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verb {
    /// Acts on the first press.
    Constructive,
    /// First press arms (row and key go red), the same key again acts.
    Destructive,
}

#[derive(Clone, Copy, Debug)]
pub struct ActionDef {
    pub label: &'static str,
    pub verb: Verb,
    /// Ask for one line of text in the command line before acting.
    pub prompt: Option<&'static str>,
    /// Acts into the other panel's folder (copy, move). Withheld when there is none.
    pub needs_target_dir: bool,
    /// The selected item cannot take this verb, and why (e.g. Start on a running unit).
    /// The key is drawn disabled and refuses with this reason, instead of failing after.
    pub withheld: Option<&'static str>,
}

impl ActionDef {
    pub const fn new(label: &'static str) -> Self {
        Self {
            label,
            verb: Verb::Constructive,
            prompt: None,
            needs_target_dir: false,
            withheld: None,
        }
    }
    /// The first reason given wins, so chain the most specific condition first.
    pub const fn withheld_if(mut self, cond: bool, reason: &'static str) -> Self {
        if cond && self.withheld.is_none() {
            self.withheld = Some(reason);
        }
        self
    }
    pub const fn destructive(mut self) -> Self {
        self.verb = Verb::Destructive;
        self
    }
    pub const fn prompt(mut self, p: &'static str) -> Self {
        self.prompt = Some(p);
        self
    }
    pub const fn into_other_panel(mut self) -> Self {
        self.needs_target_dir = true;
        self
    }
}

pub struct ActionCtx<'a> {
    pub target_dir: Option<&'a Path>,
    pub input: Option<&'a str>,
    /// Copy/move: the exact destination chosen in the dialog (may rename). None: the item's
    /// own name inside `target_dir`.
    pub dest: Option<&'a Path>,
    /// Copy/move: the person chose to replace what is at `dest`.
    pub overwrite: bool,
}

pub enum Outcome {
    Done(String),
    /// Show key/value facts in a popup (as F3 does).
    Info {
        title: String,
        rows: Vec<(String, String)>,
    },
    /// Leave the TUI and run this in the user's own terminal: sudo prompts, apt's Y/n,
    /// interactive programs. The person runs privileged commands with their own access.
    /// `verify` then says what is actually true (never blindly trust the exit code).
    RunInTerminal(TerminalRun),
    /// Slow work: run it on a worker, show it in the news bar, keep the UI live.
    Job(JobSpec),
    /// Long-running durable work: detached self-spawned worker that survives Ctrl+Q / SSH disconnect.
    DurableJob {
        label: String,
        spec: crate::durable_jobs::DurableSpec,
    },
    /// Open or mount a network share (`\\server\share` or `smb://...`).
    OpenShare(String),
    /// Open the Search options dialog pre-filled with the active panel's search spec.
    OpenSearch,
}

/// A history to draw in the details pane (Detail layout), oldest sample first.
pub struct Graph {
    /// One or two lines: (legend name, samples). An empty name means no legend.
    pub series: Vec<(String, Vec<f64>)>,
    /// Top of the y axis.
    pub max: f64,
    /// How to write a y value (percent, bytes per second, load).
    pub fmt: fn(f64) -> String,
    /// Small meters under the facts, e.g. one per CPU core: (label, 0.0..=1.0).
    pub bars: Vec<(String, f64)>,
}

pub enum Nav {
    Stay,
    /// Listing changed; put the cursor here.
    Moved(usize),
    Outcome(Outcome),
    /// Open a network share (`\\server\share`): go there if mounted, else mount it first.
    OpenShare(String),
    /// Show a folder in Files (this panel), with the cursor on `select` if given.
    OpenFiles {
        dir: PathBuf,
        select: Option<String>,
    },
}

pub trait Provider {
    fn source(&self) -> Source;
    fn title(&self) -> String;
    fn columns(&self) -> Vec<Column>;
    fn items(&self) -> &[Item];
    fn refresh(&mut self) -> Result<()>;
    /// One line under the listing describing the item at `idx`.
    fn status(&self, idx: usize) -> String;

    /// Enter.
    fn activate(&mut self, idx: usize) -> Result<Nav>;
    /// Backspace on an empty command line.
    fn back(&mut self) -> Result<Nav> {
        Ok(Nav::Stay)
    }
    /// `cd <path>` from the command line.
    fn goto(&mut self, _path: &Path) -> Result<Nav> {
        anyhow::bail!("{} has no folders to go to", self.source().label())
    }

    /// What F`key` means for the item at `idx`. The shell owns F1, F2, F3, F9 and F10.
    fn action(&self, key: u8, idx: usize) -> Option<ActionDef>;
    fn perform(&mut self, key: u8, idx: usize, ctx: &ActionCtx) -> Result<Outcome>;

    /// Does F`key` also work on several marked items at once?
    fn multi(&self, _key: u8) -> bool {
        false
    }
    /// F`key` on every marked item (`idxs`), as one action. Only called when `multi(key)`.
    fn perform_many(&mut self, key: u8, _idxs: &[usize], _ctx: &ActionCtx) -> Result<Outcome> {
        anyhow::bail!("F{key} works on one item at a time")
    }

    /// Key/value facts about the item, from memory: cheap enough to call on every frame.
    /// Feeds both the F3 popup and the live details pane.
    fn details(&self, idx: usize) -> Vec<(String, String)>;
    /// Extra facts that cost a subprocess (owning package, journal tail). F3 only.
    fn extra_details(&self, _idx: usize) -> Vec<(String, String)> {
        Vec::new()
    }
    /// A history graph for the item, if it has one (Performance).
    fn graph(&self, _idx: usize) -> Option<Graph> {
        None
    }

    /// Take the settings that concern this provider. Returns true if the listing must be
    /// re-read to reflect them.
    fn configure(&mut self, _config: &crate::config::Config) -> bool {
        false
    }

    /// How often to re-read while on screen; `None` means only on demand (Ctrl+R, actions).
    fn refresh_every(&self) -> Option<Duration> {
        None
    }

    /// Take in whatever background work has produced since the last tick (Files on a slow
    /// mount fills in sizes and dates this way; Kubernetes loads cluster listings this way)
    /// without re-reading the listing. Returns true if anything on screen changed. Cheap:
    /// called on every tick for every panel.
    fn poll(&mut self) -> bool {
        false
    }

    /// Background listing load is currently in flight (shortens the event-loop poll sleep so
    /// results render as soon as they arrive, without re-triggering `refresh()`).
    fn loading(&self) -> bool {
        false
    }

    /// Results are still arriving (a search): re-read on every tick, whatever the refresh
    /// setting says. Live output is the point; it stops by itself when the work ends.
    fn streaming(&self) -> bool {
        false
    }

    /// The folder this panel is "in", if any. Copy/move target and command-line cwd.
    fn current_dir(&self) -> Option<&Path> {
        None
    }

    /// Optional file path (e.g. a durable job's `.log` file) that `F3 View` can open in `FileView`.
    fn viewable_path(&self, _idx: usize) -> Option<PathBuf> {
        None
    }

    /// Optional summary (e.g. total size `"12.4G"`) shown in the panel footer when rows are marked.
    fn marked_summary(&self, _keys: &std::collections::HashSet<String>) -> Option<String> {
        None
    }

    /// Chat surface view for `Source::Agent` panels.
    fn chat_view(&self) -> Option<crate::provider::agent::ChatView<'_>> {
        None
    }

    /// Dashboard summary cards for `Source::Dashboard` panels.
    fn dashboard_cards(&self) -> Option<&[dashboard::DashCard]> {
        None
    }

    /// Sync live app/session state into a `Source::Dashboard` provider.
    fn sync_dashboard(
        &mut self,
        _caps: &crate::caps::Caps,
        _config: &crate::config::Config,
        _live: &dashboard::DashLiveState,
    ) {
    }

    /// Rich telemetry, GPU/context gauges, live speed graph, and `F7 Bench` results for `F9` Detail.
    fn agent_detail(&self) -> Option<crate::provider::agent::AgentDetailView<'_>> {
        None
    }

    /// Rich syntax-highlighted context preview for `Source::Find` (`Search`) in `F9` Detail.
    fn search_detail(&self, _idx: usize) -> Option<crate::provider::find::SearchDetailView> {
        None
    }

    /// Selected hit location (file + optional 1-based line + query) for `F3 View` / `Ctrl+A`.
    fn search_location(&self, _idx: usize) -> Option<crate::provider::find::SearchLocation> {
        None
    }

    /// Active search specification (used to pre-populate the `Ctrl+F` / `F7` Search dialog).
    fn search_spec(&self) -> Option<crate::provider::find::SearchSpec> {
        None
    }

    /// Total match count in a `Find` panel (used by the Dashboard `Search` summary card).
    fn search_hit_count(&self) -> Option<usize> {
        None
    }

    /// Submit a user prompt to an `Agent` panel with live workspace context.
    fn chat_submit(&mut self, _text: &str, _ctx: crate::tools::WorkspaceCtx) -> Result<()> {
        anyhow::bail!("{} is not a chat panel", self.source().label())
    }

    /// Scroll an `Agent` transcript (negative = up/older, positive = down/newer).
    fn chat_scroll(&mut self, _delta: isize) {}

    /// Clamp an `Agent` scroll offset to the last rendered `max_scroll` (avoids dead-zone after Home).
    fn chat_clamp_scroll(&mut self, _max_scroll: usize) {}

    /// Stop an active stream in an `Agent` panel. Returns true if one was running.
    fn chat_stop(&mut self) -> bool {
        false
    }

    /// Live `F7 Bench` progress for rendering in the bottom headline/news progress bar.
    fn bench_progress(&self) -> Option<crate::provider::agent::BenchProgress> {
        None
    }

    /// Live in-flight Agent tool execution for rendering in the bottom headline bar.
    fn tool_progress(&self) -> Option<crate::provider::agent::ToolProgress> {
        None
    }

    /// Saved benchmark results (Agent panel only).
    fn bench_results(&self) -> Option<&[crate::llm::BenchResult]> {
        None
    }

    /// Remove one saved benchmark entry by `(model, is_full)` (Agent panel only).
    fn remove_bench_result(&mut self, _model: &str, _is_full: bool) -> bool {
        false
    }

    /// Run the 10-step benchmark sequentially across `models` (`runs_per_model` = 1 or 3).
    fn start_batch_bench(&mut self, _models: Vec<String>, _runs_per_model: usize) -> Result<()> {
        anyhow::bail!("batch benchmark is only available in Agent")
    }

    /// Run a 3-run averaged Full Bench against the active model (Agent panel only).
    fn start_full_bench(&mut self) -> Result<()> {
        anyhow::bail!("full benchmark is only available in Agent")
    }

    /// One-shot verdict message `(text, is_error)` emitted when an `F7 Bench` finishes.
    fn take_bench_verdict(&mut self) -> Option<(String, bool)> {
        None
    }

    /// Compact bulky older tool payloads in an `Agent` session to free context budget.
    fn chat_compact(&mut self) -> Option<String> {
        None
    }

    /// Return `(label, text)` for the last code block or assistant reply in `Agent` (`Ctrl+Y`).
    fn chat_last_copyable(&self) -> Option<(String, String)> {
        None
    }

    /// Walk backward/forward through previous Agent prompts (`Ctrl+E` / `Ctrl+X`).
    fn chat_prompt_back(&mut self, _draft: &str) -> Option<String> {
        None
    }
    fn chat_prompt_forward(&mut self) -> Option<String> {
        None
    }
    fn chat_prompt_reset(&mut self) {}

    /// Pending gated tool approval waiting for explicit human review/decision.
    fn pending_approval(&self) -> Option<&crate::tools::PendingApproval> {
        None
    }

    /// Open the approval gate modal for the pending gated tool, starting a fresh TTL window.
    fn open_pending_approval(&mut self) -> Option<crate::tools::PendingApproval> {
        None
    }

    /// Deliver the human's approve/deny (or TTL-expired) decision to a paused gated tool.
    fn resolve_approval(&mut self, _approved: bool, _expired: bool) {}

    /// True once after a gated action mutated disk/services/processes so panels can refresh.
    fn take_mutated(&mut self) -> bool {
        false
    }

    /// Override audit log sink (used by deterministic tests).
    #[allow(dead_code)]
    fn set_audit_log(&mut self, _log: crate::audit::AuditLog) {}
}

/// Quote one argument for `sh -c`.
pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Modified time and size: enough to tell whether an editor saved anything.
pub fn fingerprint(p: &Path) -> Option<(std::time::SystemTime, u64)> {
    let m = std::fs::metadata(p).ok()?;
    Some((m.modified().ok()?, m.len()))
}

/// Open `path` in `editor` (a command, maybe with arguments) in the terminal. The verdict comes
/// from the file afterwards, not from the editor's exit code: quitting without saving is
/// "unchanged", not "saved".
pub fn edit_in_terminal(editor: &str, path: &Path) -> TerminalRun {
    edit_in_terminal_at_line(editor, path, None)
}

/// Open `path` in `editor`, jumping directly to 1-based `line` when the editor supports it.
pub fn edit_in_terminal_at_line(editor: &str, path: &Path, line: Option<usize>) -> TerminalRun {
    let name = sanitize(&path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    ));
    let before = fingerprint(path);
    let p = path.to_path_buf();
    let verify: Verify = Box::new(move || match (before, fingerprint(&p)) {
        (Some(_), None) => anyhow::bail!("{name} is gone after editing"),
        (None, None) => Ok(format!("{name} was not created")),
        (b, a) if b != a => Ok(format!("Saved {name}")),
        _ => Ok(format!("{name} unchanged")),
    });
    let cwd = path.parent().unwrap_or(Path::new("/"));
    let path_str = path.display().to_string();
    let cmd = match line.filter(|&l| l > 0) {
        Some(ln) => {
            let bin = editor
                .split_whitespace()
                .next()
                .and_then(|s| Path::new(s).file_name())
                .and_then(|n| n.to_str())
                .unwrap_or("");
            match bin {
                "nano" | "vim" | "nvim" | "vi" | "emacs" | "joe" | "mcedit" | "jed" | "less" => {
                    format!("{editor} +{ln} {}", shell_quote(&path_str))
                }
                "hx" | "helix" | "micro" | "subl" => {
                    format!("{editor} {}", shell_quote(&format!("{path_str}:{ln}")))
                }
                "code" | "codium" | "cursor" => {
                    format!(
                        "{editor} --goto {}",
                        shell_quote(&format!("{path_str}:{ln}"))
                    )
                }
                _ => format!("{editor} {}", shell_quote(&path_str)),
            }
        }
        None => format!("{editor} {}", shell_quote(&path_str)),
    };
    TerminalRun::new(cmd, cwd).verify(verify).full_screen()
}

/// The editor command the settings resolve to; providers keep a copy via `configure`.
pub fn default_editor() -> String {
    crate::config::Config::default().resolved_editor().0
}

/// Returns true for Unicode Format (`Cf`) / bidi override / invisible spoofing characters
/// (such as `U+202E` RLO) that can disguise filenames or paths in terminals and approval modals.
pub(crate) fn is_unsafe_format_char(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{034F}'
            | '\u{061C}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}'
            | '\u{E0000}'..='\u{E007F}'
    )
}

/// Text from the filesystem or a package database is untrusted: a file name can contain an
/// escape sequence that repaints or retitles the terminal, or a bidi override (`U+202E`) that
/// spoofs a path extension. Replace control and invisible format characters.
pub fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_control() || is_unsafe_format_char(c) {
                '?'
            } else {
                c
            }
        })
        .collect()
}

pub fn human_size(bytes: u64) -> String {
    if bytes < 10_000_000 {
        return bytes.to_string();
    }
    let units = ["K", "M", "G", "T", "P"];
    let mut v = bytes as f64 / 1024.0;
    let mut u = 0;
    while v >= 10_000.0 && u < units.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    format!("{:.0}{}", v, units[u])
}
