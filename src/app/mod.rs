//! App state and key handling. No terminal in here: keys go in, state and `pending_terminal`
//! come out, so every path a finger can take is testable with a `TestBackend`.

mod clipboard;
mod input;
mod mouse;
mod panel;
mod popup;
#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::Result;
use ratatui::layout::Rect;
use ratatui::widgets::TableState;

use crate::caps::{Cap, Caps, Probe};
use crate::config::{Config, Store};
use crate::durable_jobs::{self, DurableMonitor, DurableSpec};
use crate::history::History;
use crate::jobs::{Jobs, Landed};
use crate::provider::agent::AgentProvider;
use crate::provider::apps::AppsProvider;
use crate::provider::containers::ContainersProvider;
use crate::provider::dashboard::DashboardProvider;
use crate::provider::files::FilesProvider;
use crate::provider::find::FindProvider;
use crate::provider::jobs_panel::JobsProvider;
use crate::provider::kube::KubeProvider;
use crate::provider::network::NetworkProvider;
use crate::provider::perf::PerfProvider;
use crate::provider::processes::ProcessesProvider;
use crate::provider::services::ServicesProvider;
use crate::provider::{ActionCtx, Nav, Outcome, Provider, Source, TerminalRun, Verb, Verify};
use crate::settings::layout_from;
use crate::theme::Theme;

pub use clipboard::{osc52_sequence, write_system_clipboard};
#[cfg(test)]
pub use clipboard::encode_base64;
pub use panel::Panel;
pub use popup::{BenchSort, InputAction, Popup, SearchDialog, SearchField};


/// A destructive verb pressed once. Any other key, or a cursor move, disarms it.
/// Holds the item's *key*: an auto-refresh between the two presses can shift row numbers,
/// and the second press must confirm the thing the first one showed in red.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Armed {
    pub side: usize,
    pub item: String,
    pub key: u8,
}

/// A Backspace within this long of one that deleted text counts as the same held key, and is
/// swallowed instead of going up a folder. Longer than a key-repeat gap, shorter than a pause.
pub const BACKSPACE_HOLD: Duration = Duration::from_millis(500);

/// `last_click`'s side for clicks on Settings rows, so they never pair with a panel click.
pub(super) const SETTINGS_SIDE: usize = usize::MAX;
/// The same for list popups (F2, Alt+F8).
pub(super) const POPUP_SIDE: usize = usize::MAX - 1;

/// Two clicks on one row within this are a double click (desktops default to 400–500 ms).
pub const DOUBLE_CLICK: Duration = Duration::from_millis(400);

/// `PendingPrompt::key` for Ctrl+F: the answer starts a search, not a provider action.
pub const FIND_PROMPT: u8 = 0;
/// `PendingPrompt::key` for `+` and `-`: mark or unmark by pattern.
pub const MARK_PROMPT: u8 = 250;
pub const UNMARK_PROMPT: u8 = 251;
pub const CHMOD_PROMPT: u8 = 252;
/// `Armed::item` when a destructive key is armed on the marked rows rather than one row.
pub const MARKED: &str = "\0marked";

#[derive(Clone, Debug)]
pub struct PendingPrompt {
    pub side: usize,
    pub item: Option<String>,
    pub key: u8,
    pub label: &'static str,
}



/// Where clickable things were drawn last frame. Written by `ui::draw`, read by mouse handling.
#[derive(Default)]
pub struct Hit {
    pub settings_button: Rect,
    /// `[Dash]` button in the top bar; a click toggles the 2.0 Dashboard grid.
    pub dash_button: Rect,
    /// sudo / systemd / docker badges; a click explains them.
    pub badges: Rect,
    /// The setting rows of the open Settings popup, one per line.
    pub settings_rows: Option<Rect>,
    /// A list popup's rows (F2 sources, Alt+F8 history) and the entry its first row shows.
    pub popup_list: Option<(Rect, usize)>,
    /// The rows of the Search options dialog, when open.
    pub search_rows: Option<Rect>,
    /// The × close button at the top right.
    pub close: Rect,
    /// How far F1 Help can scroll on this screen (0: it fits).
    pub help_max: u16,
    /// How far the Agent transcript can scroll up on this screen (prevents Home dead-zone).
    pub chat_max_scroll: usize,
    /// The table area of each panel (header row included), when on screen.
    pub lists: [Option<Rect>; 2],
    /// Card hitboxes when the active panel is `Source::Dashboard`.
    pub dash_cards: Vec<Rect>,
    /// Number of columns in the rendered Dashboard grid (for ↑/↓ navigation).
    pub dash_cols: usize,
    pub keybar: Rect,
    pub key_cell: u16,
}

/// F9 cycles these. Split is the classic two-panel view; Detail gives the active panel the
/// width and turns the other side into a live details pane; Full is the panel alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    Split,
    Detail,
    Full,
}

impl Layout {
    pub(super) fn next(self) -> Self {
        match self {
            Layout::Split => Layout::Detail,
            Layout::Detail => Layout::Full,
            Layout::Full => Layout::Split,
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Layout::Split => "Split",
            Layout::Detail => "Detail",
            Layout::Full => "Full",
        }
    }
}

/// Title for the top-bar `Status` popup (used by both drawing and click-to-toggle hit testing).
pub const STATUS_TITLE: &str = "System Status";

/// Non-armed command-line notices auto-expire so `agent>` / shell prompts never stay hidden.
const MESSAGE_TTL: Duration = Duration::from_secs(5);

pub struct Message {
    pub text: String,
    pub error: bool,
    pub at: Instant,
}

pub struct App {
    pub panels: [Panel; 2],
    pub active: usize,
    pub cmdline: String,
    /// Character index of the editing cursor inside `cmdline` (`0..=cmdline.chars().count()`).
    pub cmdline_cursor: usize,
    pub prompt: Option<PendingPrompt>,
    pub armed: Option<Armed>,
    pub popup: Option<Popup>,
    pub message: Option<Message>,
    pub term_caps: crate::theme::TermCaps,
    /// Optional session-only display mode override from CLI (`--color` / `--ascii`).
    pub display_override: Option<crate::config::DisplayMode>,
    pub theme: Theme,
    pub layout: Layout,
    pub config: Config,
    pub store: Store,
    pub hit: Hit,
    pub quit: bool,
    /// Set when something must run in the real terminal; the main loop takes it.
    pub pending_terminal: Option<TerminalRun>,
    /// Set when text should be copied to the terminal clipboard via OSC 52; main loop takes it.
    pub pending_clipboard: Option<String>,
    /// In-app fallback clipboard (last copied input/reply) used when no host clipboard utility exists.
    last_yanked: Option<String>,
    pub jobs: Jobs,
    /// Detached durable background jobs that survive Ctrl+Q and SSH disconnects.
    pub durable: DurableMonitor,
    /// sudo, systemd, Docker: probed in the background, shown as top-bar badges.
    pub probe: Probe,
    pub history: History,
    /// Shares opened before (the Network view lists them); None in tests.
    pub shares_file: Option<PathBuf>,
    /// Last workspace session (panels, folders, active side, layout); None in tests.
    pub session_file: Option<PathBuf>,
    /// The ticker's clock: scroll position and still-mode item both derive from it.
    pub started: Instant,
    /// When the last Backspace deleted text (or was swallowed). See `BACKSPACE_HOLD`.
    pub backspace_guard: Option<Instant>,
    /// Quit was asked while jobs run; the same again quits. Any other key or click disarms.
    pub quit_armed: bool,
    /// A folder to open once the terminal round-trip in flight is checked and fine (a network
    /// share that is being mounted).
    pub after_open: Option<PathBuf>,
    /// The last left click on a row (when, side, row), to spot a double click.
    pub last_click: Option<(Instant, usize, usize)>,
    pub host: String,
    /// Stashed Agent provider so switching a panel away via F2 and back preserves the chat.
    saved_agent: Option<Box<dyn Provider>>,
    /// Previous (source, layout) before opening Dashboard via `[Dash]` / `F2`, for `Esc` return.
    dash_return: Option<(Source, Layout)>,
    /// Last Search specification used in this session (reused to preserve mode/flags on Ctrl+F).
    last_search: Option<crate::provider::find::SearchSpec>,
    /// Match count recorded for `last_search` (updated live as streaming search results arrive).
    last_search_hits: usize,
    /// Cached top benchmark score from `bench.json` (reloaded only when dirty, never every tick).
    top_bench_cache: Option<(String, usize, usize, Option<f64>)>,
    pub(super) top_bench_dirty: bool,
    /// Micro-transition clocks (zero idle CPU: only active for ~130 ms on focus/modal changes).
    focus_anim: Option<Instant>,
    popup_anim: Option<Instant>,
    last_active_seen: usize,
    last_popup_seen: bool,
}

pub(super) fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| "/".into())
}


impl App {
    pub fn new(start: PathBuf, config_path: PathBuf) -> Result<Self> {
        let (config, store) = Store::load(config_path);
        let llm_url = config.llm_url.clone();
        let left = FilesProvider::new(start.clone())?;
        let right = FilesProvider::new(start.clone())?;
        let broken = store.broken.clone();
        let term_caps = crate::theme::TermCaps::detect();
        let mut app = Self {
            panels: [
                Panel::new(Box::new(left), start.clone()),
                Panel::new(Box::new(right), start),
            ],
            active: 0,
            cmdline: String::new(),
            cmdline_cursor: 0,
            prompt: None,
            armed: None,
            popup: None,
            message: None,
            term_caps,
            display_override: None,
            theme: Theme::rusty_for(term_caps),
            layout: layout_from(config.layout),
            config,
            store,
            hit: Hit::default(),
            quit: false,
            pending_terminal: None,
            pending_clipboard: None,
            last_yanked: None,
            jobs: Jobs::default(),
            durable: DurableMonitor::new(durable_jobs::default_dir(), !cfg!(test)),
            // Tests must not depend on what this machine has installed.
            probe: if cfg!(test) {
                Probe::pinned(Caps {
                    sudo: Cap::Ok("test".into()),
                    systemd: Cap::Ok("test".into()),
                    docker: Cap::Ok("test".into()),
                    llm: Cap::Ok("test".into()),
                    k8s: Cap::Missing("kubectl is not installed".into()),
                })
            } else {
                Probe::start(llm_url)
            },
            // Tests keep history in memory; they never touch ~/.local/state.
            history: History::load((!cfg!(test)).then(crate::history::default_path)),
            shares_file: (!cfg!(test)).then(crate::net::recent_path),
            session_file: (!cfg!(test)).then(crate::session::default_path),
            started: Instant::now(),
            backspace_guard: None,
            last_click: None,
            after_open: None,
            quit_armed: false,
            host: crate::ticker::hostname(),
            saved_agent: None,
            dash_return: None,
            last_search: None,
            last_search_hits: 0,
            top_bench_cache: None,
            top_bench_dirty: !cfg!(test),
            focus_anim: None,
            popup_anim: None,
            last_active_seen: 0,
            last_popup_seen: false,
        };
        app.apply_config();
        let restored = if let Some(sf) = app.session_file.clone() {
            app.restore_session_from(&sf)
        } else {
            false
        };
        if !cfg!(test)
            && !restored
            && app.config.startup_view == crate::config::StartupView::Dashboard
            && app.switch_source(app.active, Source::Dashboard).is_ok()
        {
            app.layout = Layout::Full;
        }
        if let Some(why) = broken {
            app.message_error(format!("Settings: {why}. Using defaults; not saving."));
        }
        Ok(app)
    }

    /// Effective terminal capabilities after applying CLI or Settings display-mode overrides.
    pub fn effective_caps(&self) -> crate::theme::TermCaps {
        self.term_caps
            .resolve(self.display_override.unwrap_or(self.config.display))
    }

    /// Apply a session-only display mode override from `--color` / `--ascii` without editing config.toml.
    pub fn set_display_override(&mut self, mode: crate::config::DisplayMode) {
        self.display_override = Some(mode);
        self.apply_config();
    }

    /// Push settings into everything that reads them. Safe to call any time.
    pub fn apply_config(&mut self) {
        let caps = self.effective_caps();
        if let Some(t) = Theme::by_name_for(&self.config.skin, caps) {
            self.theme = t;
        }
        self.theme.rich = self.config.ui_style == crate::config::UiStyle::Rich
            && !caps.limited_font
            && !caps.ascii;
        self.probe.set_llm_url(&self.config.llm_url);
        crate::llm::set_api_key_env(&self.config.llm_api_key_env);
        for p in &mut self.panels {
            if p.provider.configure(&self.config) {
                let _ = p.refresh();
            }
        }
        if let Some(saved) = &mut self.saved_agent {
            let _ = saved.configure(&self.config);
        }
        self.sync_dashboards();
    }

    /// True when the LLM endpoint reported models and `config.llm_model` is not among them.
    pub fn is_llm_model_missing(&self) -> bool {
        let cur = self.config.llm_model.trim();
        if cur.is_empty() {
            return false;
        }
        let models = self.probe.llm_models();
        !models.is_empty() && !models.iter().any(|m| m == cur)
    }

    /// Push fresh config/caps/live context into any open Dashboard panel immediately.
    pub(super) fn sync_dashboards(&mut self) {
        self.refresh_top_bench_if_dirty();
        let caps = self.probe.get();
        for side in 0..2 {
            if self.panels[side].provider.source() == Source::Dashboard {
                let last_dir = self.panels[side].last_dir.clone();
                let live = self.dash_live_state_for_dir(&last_dir);
                self.panels[side]
                    .provider
                    .sync_dashboard(&caps, &self.config, &live);
            }
        }
    }

    pub(super) fn refresh_top_bench_if_dirty(&mut self) {
        if !self.top_bench_dirty {
            return;
        }
        self.top_bench_dirty = false;
        if cfg!(test) {
            self.top_bench_cache = None;
            return;
        }
        let bench_path = crate::history::default_path().with_file_name("bench.json");
        let mut results = crate::provider::agent::load_bench_from(&bench_path);
        results.sort_by(|a, b| {
            b.quality_pct()
                .total_cmp(&a.quality_pct())
                .then_with(|| {
                    b.decode_tps
                        .unwrap_or(0.0)
                        .total_cmp(&a.decode_tps.unwrap_or(0.0))
                })
        });
        self.top_bench_cache = results
            .into_iter()
            .next()
            .map(|r| (r.model, r.tool_passed, r.tool_total, r.decode_tps));
    }

    pub fn is_agent_active(&self) -> bool {
        self.panels[self.active].provider.source() == Source::Agent
    }

    /// Path of the currently selected regular file in `Files` or `Find`, if any (enables `F3 View`).
    pub fn selected_file_path(&self) -> Option<PathBuf> {
        let p = &self.panels[self.active];
        if !p.has_selection() {
            return None;
        }
        let item = p.provider.items().get(p.cursor)?;
        if matches!(
            item.kind,
            crate::provider::ItemKind::Up
                | crate::provider::ItemKind::Dir
                | crate::provider::ItemKind::Header
        ) {
            return None;
        }
        match p.provider.source() {
            Source::Files => p.provider.viewable_path(p.cursor).or_else(|| {
                let path = p.provider.current_dir()?.join(&item.name);
                path.is_file().then_some(path)
            }),
            Source::Find => p.provider.viewable_path(p.cursor),
            _ => p.provider.viewable_path(p.cursor),
        }
    }


    pub fn any_streaming(&self) -> bool {
        self.panels.iter().any(|p| p.provider.streaming())
            || self.saved_agent.as_ref().is_some_and(|p| p.streaming())
    }

    pub fn any_loading(&self) -> bool {
        self.panels.iter().any(|p| p.provider.loading())
    }

    /// True during the brief (~130 ms) ease-out transition after a panel focus switch or modal open.
    /// Returns false immediately once settled so idle CPU stays at zero.
    pub fn animating(&self) -> bool {
        if !self.theme.rich || cfg!(test) {
            return false;
        }
        const ANIM_WINDOW: Duration = Duration::from_millis(140);
        self.focus_anim
            .is_some_and(|t| t.elapsed() < ANIM_WINDOW)
            || self
                .popup_anim
                .is_some_and(|t| t.elapsed() < ANIM_WINDOW)
    }

    /// Cubic ease-out progress (`0.0..=1.0`) for panel focus crossfade (`1.0` when settled or Flat).
    pub fn focus_progress(&self) -> f32 {
        if !self.theme.rich || cfg!(test) {
            return 1.0;
        }
        let Some(at) = self.focus_anim else {
            return 1.0;
        };
        let t = (at.elapsed().as_secs_f32() / 0.13).clamp(0.0, 1.0);
        1.0 - (1.0 - t).powi(3)
    }

    /// Cubic ease-out progress (`0.0..=1.0`) for modal backdrop fade-in (`1.0` when settled or Flat).
    pub fn popup_progress(&self) -> f32 {
        if !self.theme.rich || cfg!(test) {
            return 1.0;
        }
        let Some(at) = self.popup_anim else {
            return 1.0;
        };
        let t = (at.elapsed().as_secs_f32() / 0.12).clamp(0.0, 1.0);
        1.0 - (1.0 - t).powi(3)
    }

    /// Stop any in-flight Agent stream, tool, or benchmark before exiting.
    pub fn stop_background(&mut self) {
        for p in &mut self.panels {
            p.provider.chat_stop();
        }
        if let Some(saved) = &mut self.saved_agent {
            saved.chat_stop();
        }
    }

    /// Active `F7 Bench` progress across either panel or the stashed Agent provider,
    /// drawn in the headline/news progress bar just like file copy jobs.
    pub fn active_bench_progress(&self) -> Option<crate::provider::agent::BenchProgress> {
        self.panels
            .iter()
            .find_map(|p| p.provider.bench_progress())
            .or_else(|| self.saved_agent.as_ref().and_then(|p| p.bench_progress()))
    }

    /// Active background Agent tool execution (e.g. `delete_path`, `copy_directory`, `move_file`),
    /// drawn centered in the headline bar while it runs.
    pub fn active_tool_progress(&self) -> Option<crate::provider::agent::ToolProgress> {
        self.panels
            .iter()
            .find_map(|p| p.provider.tool_progress())
            .or_else(|| self.saved_agent.as_ref().and_then(|p| p.tool_progress()))
    }

    /// Pending Agent approval gate across either panel or the stashed Agent provider, plus
    /// whether it belongs to the currently active panel.
    pub fn pending_gate(&self) -> Option<(&crate::tools::PendingApproval, bool)> {
        if let Some(a) = self.panels[self.active].provider.pending_approval() {
            return Some((a, true));
        }
        if let Some(a) = self.panels[self.other()].provider.pending_approval() {
            return Some((a, false));
        }
        self.saved_agent
            .as_ref()
            .and_then(|p| p.pending_approval())
            .map(|a| (a, false))
    }

    /// Whether any approval or destructive delete gate is currently awaiting operator attention.
    pub fn has_active_gate(&self) -> bool {
        matches!(self.popup, Some(Popup::Approve { .. } | Popup::Delete(_)))
            || self.pending_gate().is_some()
    }

    pub fn message_error(&mut self, text: String) {
        self.message = Some(Message {
            text,
            error: true,
            at: Instant::now(),
        });
    }

    /// Post a completion verdict to the auto-expiring headline bar (never hides `agent>` or shell prompt).
    pub(crate) fn verdict(&mut self, text: impl Into<String>, error: bool) {
        let text = text.into();
        self.message = None;
        if !text.is_empty() {
            self.jobs.verdict = Some(crate::jobs::Verdict {
                text,
                error,
                at: Instant::now(),
            });
        }
    }

    /// Mouse: a click on ⚙ opens settings, on a row selects it, on the key bar presses the key.
    /// Ctrl+Q or ×. With jobs running, the first ask only warns: quitting abandons them.
    pub(super) fn request_quit(&mut self, confirmed: bool) {
        let n = self.jobs.running.len();
        if n == 0 || confirmed {
            self.quit = true;
            return;
        }
        self.quit_armed = true;
        let what = if n == 1 {
            "1 job is running".to_string()
        } else {
            format!("{n} jobs are running")
        };
        self.message = Some(Message {
            text: format!(
                "{what}: Ctrl+Q (or ×) again quits and cancels them. Any other key stays."
            ),
            error: true,
            at: Instant::now(),
        });
    }

    pub fn other(&self) -> usize {
        1 - self.active
    }

    pub(crate) fn info(&mut self, text: impl Into<String>) {
        self.message = Some(Message {
            text: text.into(),
            error: false,
            at: Instant::now(),
        });
    }

    pub(super) fn error(&mut self, e: anyhow::Error) {
        self.message = Some(Message {
            text: format!("{e:#}"),
            error: true,
            at: Instant::now(),
        });
    }

    /// Is F`key` usable in the active panel right now? `Err` carries the reason it is withheld.
    pub fn key_available(&self, side: usize, key: u8) -> Result<(), String> {
        let panel = &self.panels[side];
        let marked = panel.marked();
        if let Some(&first) = marked.first() {
            // With marks, F-keys act on the marked rows, not the cursor row.
            let Some(def) = panel.provider.action(key, first) else {
                return Err(format!("F{key} does nothing here"));
            };
            if !panel.provider.multi(key) {
                return Err(format!(
                    "F{key} {} works on one item; Esc clears the {} marks",
                    def.label,
                    marked.len()
                ));
            }
            return self.target_ok(side, key, def.label, def.needs_target_dir);
        }
        if !panel.has_selection() {
            return Err(format!("F{key}: no row matches the filter (Esc clears it)"));
        }
        let Some(def) = panel.provider.action(key, panel.cursor) else {
            return Err(format!("F{key} does nothing here"));
        };
        if let Some(why) = def.withheld {
            return Err(format!("F{key} {}: {why}", def.label));
        }
        if panel.provider.source() == Source::Agent
            && matches!(key, 5 | 7)
            && let Cap::Missing(why) = self.probe.get().llm
        {
            return Err(format!("F{key} {}: {why}", def.label));
        }
        self.target_ok(side, key, def.label, def.needs_target_dir)
    }

    /// Copy and move need the other panel on screen, showing a folder.
    fn target_ok(&self, side: usize, key: u8, label: &str, needs: bool) -> Result<(), String> {
        if needs {
            if self.layout != Layout::Split {
                return Err(format!(
                    "F{key} {label} needs the other panel on screen (F9 Layout)"
                ));
            }
            if self.panels[1 - side].provider.current_dir().is_none() {
                return Err(format!("F{key} {label} needs a folder in the other panel"));
            }
        }
        Ok(())
    }

    /// Expanded System Status popup opened by clicking the top-bar `Status` button.
    pub fn show_system(&mut self) {
        let caps = self.probe.get();
        let mut rows: Vec<(String, String)> = Vec::new();

        // System overview
        rows.push(("System".into(), String::new()));
        rows.push((
            "Version".into(),
            format!("rusty-commander {}", env!("CARGO_PKG_VERSION")),
        ));
        let host_line = match crate::ticker::uptime() {
            Some(up) => format!("{} · up {}", self.host, crate::ticker::format_uptime(up)),
            None => self.host.clone(),
        };
        rows.push(("Host".into(), host_line));
        rows.push((
            "Display".into(),
            format!("{} · {}", self.theme.name, self.effective_caps().summary()),
        ));
        let cfg_path = match std::env::var("HOME") {
            Ok(h) if !h.is_empty() => self
                .store
                .path
                .display()
                .to_string()
                .replacen(&h, "~", 1),
            _ => self.store.path.display().to_string(),
        };
        let cfg_line = match &self.store.broken {
            Some(why) => format!("{cfg_path} (error: {why})"),
            None => cfg_path,
        };
        rows.push(("Config".into(), cfg_line));

        // Subsystems (all five capabilities, including Kubernetes)
        rows.push((String::new(), String::new()));
        rows.push(("Subsystems".into(), String::new()));
        for (name, cap) in [
            ("sudo", &caps.sudo),
            (crate::caps::SERVICE_MGR_LABEL, &caps.systemd),
            ("docker", &caps.docker),
            ("llm", &caps.llm),
            ("k8s", &caps.k8s),
        ] {
            let mark = match cap {
                Cap::Ok(_) => "✓",
                Cap::Warn(_) => "!",
                Cap::Missing(_) => "✗",
                Cap::Unknown => "…",
            };
            rows.push((format!("{mark} {name}"), cap.why().to_string()));
        }

        // Agent, MCP, and durable background jobs
        rows.push((String::new(), String::new()));
        rows.push(("Agent & Jobs".into(), String::new()));
        let llm_url = self.config.llm_url.trim();
        let llm_summary = if llm_url.is_empty() {
            "not configured".into()
        } else {
            let model = self.config.llm_model.trim();
            if model.is_empty() {
                let n = self.probe.llm_models().len();
                if n > 0 {
                    format!("{llm_url} ({n} live model{})", if n == 1 { "" } else { "s" })
                } else {
                    llm_url.to_string()
                }
            } else if self.is_llm_model_missing() {
                format!("{llm_url} · {model} (not on server — F5 in Agent)")
            } else {
                format!("{llm_url} · {model}")
            }
        };
        rows.push(("LLM".into(), llm_summary));
        let mcp_summary = if self.config.mcp_servers.is_empty() {
            "none configured ([mcp_servers.<name>] in config.toml)".into()
        } else {
            let active: Vec<String> = self
                .config
                .mcp_servers
                .iter()
                .map(|(name, cfg)| {
                    let kind = if cfg.command.is_some() {
                        "stdio"
                    } else if cfg.url.is_some() {
                        "http"
                    } else {
                        "invalid"
                    };
                    if cfg.enabled {
                        format!("{name} ({kind})")
                    } else {
                        format!("{name} (disabled)")
                    }
                })
                .collect();
            format!("{} configured: {}", active.len(), active.join(", "))
        };
        rows.push(("MCP servers".into(), mcp_summary));
        let running_durable = self.durable.running.len();
        let jobs_summary = if running_durable == 0 {
            "none running".into()
        } else {
            format!(
                "{running_durable} running (F2 → Jobs)"
            )
        };
        rows.push(("Durable jobs".into(), jobs_summary));

        self.popup = Some(Popup::Info {
            title: STATUS_TITLE.into(),
            rows,
        });
    }

    pub(super) fn ask_find(&mut self) {
        self.open_search_dialog();
    }

    /// Open the interactive Search options dialog pre-filled with the active folder & last flags.
    pub(super) fn open_search_dialog(&mut self) {
        let side = self.active;
        let spec = if let Some(existing) = self.panels[side].provider.search_spec() {
            existing
        } else {
            let dir = self.panels[side]
                .provider
                .current_dir()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| self.panels[side].last_dir.clone());
            let mut s = self
                .last_search
                .clone()
                .unwrap_or_else(|| crate::provider::find::SearchSpec::new(dir.clone()));
            s.root = dir;
            s.query.clear();
            s
        };
        self.cancel_prompt();
        self.popup = Some(Popup::Search(popup::SearchDialog::new(side, spec)));
    }

    pub(super) fn ask_chmod(&mut self) {
        let p = &self.panels[self.active];
        let Some(dir) = p.provider.current_dir() else {
            self.error(anyhow::anyhow!(
                "chmod requires a writable Files folder (exit archive first)"
            ));
            return;
        };
        if !p.has_selection() {
            self.error(anyhow::anyhow!("nothing selected"));
            return;
        }
        let item = &p.provider.items()[p.cursor];
        if item.kind == crate::provider::ItemKind::Up && p.marked().is_empty() {
            self.error(anyhow::anyhow!("cannot chmod `..`"));
            return;
        }
        let current_octal = if p.marked().is_empty() {
            use std::os::unix::fs::PermissionsExt;
            std::fs::symlink_metadata(dir.join(&item.name))
                .ok()
                .map(|m| format!("{:04o}", m.permissions().mode() & 0o7777))
                .unwrap_or_default()
        } else {
            String::new()
        };
        let target_label = if p.marked().is_empty() {
            format!("chmod {}", crate::provider::sanitize(&item.name))
        } else {
            format!("chmod {} marked item(s)", p.marked().len())
        };
        let cursor = current_octal.chars().count();
        self.popup = Some(Popup::Input {
            side: self.active,
            title: "Permissions (chmod)".into(),
            label: target_label,
            hint: "Octal (e.g. 0755, 0644) or symbolic (+x, -x, go-rwx)".into(),
            value: current_octal,
            cursor,
            action: InputAction::Chmod,
        });
    }

    pub(super) fn apply_chmod_prompt(&mut self, side: usize, spec: &str) {
        let spec = spec.trim();
        if spec.is_empty() {
            return;
        }
        let p = &self.panels[side];
        let Some(dir) = p.provider.current_dir().map(Path::to_path_buf) else {
            self.error(anyhow::anyhow!("chmod requires a writable Files folder"));
            return;
        };
        let marked = p.marked();
        let targets: Vec<PathBuf> = if !marked.is_empty() {
            marked
                .into_iter()
                .filter_map(|i| p.provider.items().get(i))
                .map(|it| dir.join(&it.name))
                .collect()
        } else if let Some(it) = p.provider.items().get(p.cursor)
            && it.kind != crate::provider::ItemKind::Up
        {
            vec![dir.join(&it.name)]
        } else {
            self.error(anyhow::anyhow!("nothing selected"));
            return;
        };
        if targets.len() == 1 {
            match crate::provider::files::apply_chmod(&targets[0], spec) {
                Ok(msg) => {
                    self.verdict(msg, false);
                    self.refresh_quiet();
                }
                Err(e) => self.error(e),
            }
        } else {
            let mut ok = 0usize;
            let mut errs = Vec::new();
            for path in &targets {
                match crate::provider::files::apply_chmod(path, spec) {
                    Ok(_) => ok += 1,
                    Err(e) => errs.push(format!("{e:#}")),
                }
            }
            self.refresh_quiet();
            if errs.is_empty() {
                self.verdict(format!("chmod `{spec}` applied to {ok} items"), false);
            } else {
                self.error(anyhow::anyhow!(
                    "chmod {ok}/{} succeeded; errors: {}",
                    targets.len(),
                    errs.join("; ")
                ));
            }
        }
    }

    /// One-key sibling handoff (`Ctrl+A`): open/focus Rusty in the opposite panel and
    /// pre-fill the chat line with the selected item's context.
    pub(super) fn ask_rusty(&mut self) {
        if self.is_agent_active() {
            self.info("Already in Agent — type your question below and press Enter");
            return;
        }
        if let Cap::Missing(why) = self.probe.get().llm {
            self.message_error(format!("Ask Rusty (Ctrl+A): {why}"));
            return;
        }
        let p = &self.panels[self.active];
        let src = p.provider.source();
        let title = crate::provider::sanitize(&p.provider.title());
        let subject = if p.has_selection() {
            let item = &p.provider.items()[p.cursor];
            if item.kind == crate::provider::ItemKind::Up {
                format!("{} ({title})", src.label())
            } else if src == Source::Files
                && let Some(dir) = p.provider.current_dir()
            {
                let full = dir.join(&item.name);
                let kind = if item.kind == crate::provider::ItemKind::Dir {
                    "folder"
                } else {
                    "file"
                };
                format!(
                    "{kind} {}",
                    crate::provider::sanitize(&full.display().to_string())
                )
            } else if src == Source::Find
                && let Some(loc) = p.provider.search_location(p.cursor)
            {
                let path_s = crate::provider::sanitize(&loc.path.display().to_string());
                match loc.line {
                    Some(ln) => format!("file {path_s}:{ln}"),
                    None => format!("file {path_s}"),
                }
            } else {
                let mut facts: Vec<String> = p
                    .provider
                    .details(p.cursor)
                    .into_iter()
                    .filter(|(_, v)| !v.trim().is_empty() && v.trim() != "—")
                    .take(3)
                    .map(|(k, v)| {
                        let clean_v: String =
                            crate::provider::sanitize(&v).chars().take(36).collect();
                        format!("{}={clean_v}", crate::provider::sanitize(&k))
                    })
                    .collect();
                if facts.is_empty() {
                    format!(
                        "{} `{}` ({title})",
                        src.label(),
                        crate::provider::sanitize(&item.name)
                    )
                } else {
                    facts.truncate(3);
                    format!(
                        "{} `{}` ({}; {title})",
                        src.label(),
                        crate::provider::sanitize(&item.name),
                        facts.join(", ")
                    )
                }
            }
        } else {
            format!("{} ({title})", src.label())
        };

        let target = self.other();
        if let Err(e) = self.switch_source(target, Source::Agent) {
            self.error(e);
            return;
        }
        self.cancel_prompt();
        self.active = target;
        self.set_cmdline(format!("Inspect {subject}: "));
        self.verdict(
            "Handed off to Rusty — press Enter to send or add your question",
            false,
        );
    }

    /// Replace the panel with live results and start the walk.
    pub(super) fn start_find(&mut self, side: usize, pattern: &str) {
        let root = self.panels[side]
            .provider
            .current_dir()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.panels[side].last_dir.clone());
        let mut spec = crate::provider::find::SearchSpec::new(root);
        spec.query = pattern.to_string();
        spec.mode = crate::provider::find::SearchMode::Name;
        if let Err(e) = self.try_start_search(side, spec) {
            self.error(e);
        }
    }

    /// Validate `spec`, replace `panels[side]` with a live `FindProvider`, and spawn its job.
    pub(super) fn try_start_search(
        &mut self,
        side: usize,
        spec: crate::provider::find::SearchSpec,
    ) -> Result<()> {
        let root = spec.root.clone();
        let (mut provider, job) = FindProvider::start_spec(spec.clone())?;
        provider.configure(&self.config);
        self.last_search = Some(spec);
        self.last_search_hits = 0;
        let panel = &mut self.panels[side];
        panel.last_dir = root;
        let old = std::mem::replace(&mut panel.provider, Box::new(provider));
        if old.source() == Source::Agent {
            self.saved_agent = Some(old);
        }
        panel.cursor = 0;
        panel.state = TableState::default();
        panel.new_listing();
        self.jobs.spawn(side, job);
        Ok(())
    }

    /// Put Files in this panel at `dir`, cursor on `select`.
    pub(super) fn open_files(&mut self, side: usize, dir: PathBuf, select: Option<String>) -> Result<()> {
        if let Some(hits) = self.panels[side].provider.search_hit_count() {
            self.last_search_hits = hits;
        }
        let mut provider = FilesProvider::new(dir.clone())?;
        if provider.configure(&self.config) {
            provider.refresh()?;
        }
        let panel = &mut self.panels[side];
        panel.provider = Box::new(provider);
        panel.state = TableState::default();
        panel.new_listing();
        panel.last_dir = dir;
        panel.cursor = select.and_then(|k| panel.index_of(&k)).unwrap_or(0);
        Ok(())
    }

    /// Go to a network share: straight there if it is mounted, else mount it in the terminal
    /// and open it once the mount is proven.
    pub(super) fn open_share(&mut self, share: crate::net::Share) {
        use crate::net;
        // SAFETY: getuid/getgid have no preconditions and cannot fail.
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        if let Some(root) = net::mounted(&share, uid) {
            if let Some(f) = &self.shares_file {
                net::remember(f, &share.unc());
            }
            if let Err(e) = self.open_files(self.active, share.inside(&root), None) {
                self.error(e);
            }
            return;
        }
        let has = |p: &str| {
            if p.starts_with('/') {
                Path::new(p).exists()
            } else {
                crate::caps::in_path(p)
            }
        };
        let bus = std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some();
        let Some(m) = net::method(net::is_wsl(), has, bus) else {
            self.error(anyhow::anyhow!(net::no_method(&share)));
            return;
        };
        let user = std::env::var("USER").unwrap_or_else(|_| uid.to_string());
        let (cmd, root) = net::mount_command(&share, m, uid, gid, &user);
        self.after_open = Some(share.inside(&root));
        let unc = crate::provider::sanitize(&share.unc());
        let remember_in = self.shares_file.clone();
        let verify: Verify = Box::new(move || match net::mounted(&share, uid) {
            Some(at) => {
                if let Some(f) = remember_in {
                    net::remember(&f, &share.unc());
                }
                Ok(format!("Mounted {unc} at {}", at.display()))
            }
            None => anyhow::bail!(
                "{unc} is not mounted (wrong name or password, or the server is not reachable)"
            ),
        });
        // Failures pause so the error can be read; success comes straight back.
        self.pending_terminal = Some(TerminalRun::new(cmd, home()).verify(verify).full_screen());
    }

    /// F-keys with marks: one action on every marked item (key_available checked `multi`).
    pub(super) fn fkey_marked(&mut self, side: usize, key: u8, marked: Vec<usize>, armed: Option<Armed>) {
        let panel = &self.panels[side];
        if let Some(job) = marked
            .iter()
            .filter_map(|&i| panel.key_at(i))
            .find_map(|k| self.jobs.is_busy(side, &k))
        {
            let why = format!("busy: {}", job.label);
            self.error(anyhow::anyhow!(why));
            return;
        }
        let def = panel
            .provider
            .action(key, marked[0])
            .expect("checked by key_available");
        if def.needs_target_dir {
            self.start_transfer(side, &marked, key, def.label);
            return;
        }
        if def.verb == Verb::Destructive {
            // Armed on the marked set as a whole; marking anything is a key, which disarms.
            let this = Armed {
                side,
                item: MARKED.into(),
                key,
            };
            if armed.as_ref() != Some(&this) {
                self.message_error(format!(
                    "F{key} again to {} {} marked items. Any other key cancels.",
                    def.label,
                    marked.len()
                ));
                self.armed = Some(this);
                return;
            }
        }
        let ctx = ActionCtx {
            target_dir: None,
            input: None,
            dest: None,
            overwrite: false,
        };
        let r = self.panels[side].provider.perform_many(key, &marked, &ctx);
        if r.is_ok() {
            self.panels[side].marks.clear();
        }
        self.land(side, r);
    }

    pub(super) fn fkey(&mut self, key: u8, armed: Option<Armed>) {
        let side = self.active;
        let idx = self.panels[side].cursor;
        if let Err(why) = self.key_available(side, key) {
            self.error(anyhow::anyhow!(why));
            return;
        }
        let marked = self.panels[side].marked();
        if !marked.is_empty() {
            return self.fkey_marked(side, key, marked, armed);
        }
        let def = self.panels[side]
            .provider
            .action(key, idx)
            .expect("checked by key_available");
        let item = self.panels[side].key_at(idx);

        if let Some(job) = item.as_deref().and_then(|k| self.jobs.is_busy(side, k)) {
            let why = format!("busy: {}", job.label);
            self.error(anyhow::anyhow!(why));
            return;
        }

        // Copy and move between real Files folders: open the NC transfer/conflict dialog.
        // Virtual sources (e.g. F5 Extract from inside a read-only archive): ask for the
        // destination folder pre-filled with the opposite panel's folder (when confirm_transfer
        // is on), or extract directly when confirm_transfer is off.
        if def.needs_target_dir {
            if self.panels[side].provider.current_dir().is_some() {
                self.start_transfer(side, &[idx], key, def.label);
            } else if self.config.confirm_transfer {
                let default_dst = self.panels[1 - side]
                    .provider
                    .current_dir()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default();
                self.set_cmdline(default_dst);
                self.prompt = Some(PendingPrompt {
                    side,
                    item,
                    key,
                    label: "Extract to folder: ",
                });
            } else {
                self.perform(side, idx, key, None);
            }
            return;
        }

        if def.verb == Verb::Destructive {
            if self.panels[side].provider.source() == Source::Agent && key == 7 {
                let this = Armed {
                    side,
                    item: "agent:bench".into(),
                    key,
                };
                if armed.as_ref() == Some(&this) {
                    self.perform(side, idx, key, None);
                    return;
                }
                let model = crate::provider::sanitize(if self.config.llm_model.trim().is_empty() {
                    crate::llm::DEFAULT_LLM_MODEL
                } else {
                    self.config.llm_model.trim()
                });
                self.message_error(format!(
                    "WARNING: Bench clears current chat & graph and warms up {model} for fresh data — F7 again to start (any other key cancels)"
                ));
                self.armed = Some(this);
                return;
            }
            let Some(item) = item else {
                self.error(anyhow::anyhow!("nothing selected"));
                return;
            };
            let this = Armed { side, item, key };
            if armed.as_ref() == Some(&this) {
                self.perform(side, idx, key, None);
                return;
            }
            let name = self.panels[side].provider.items()[idx].name.clone();
            self.message_error(format!(
                "F{key} again to {} {name}. Any other key cancels.",
                def.label
            ));
            self.armed = Some(this);
            return;
        }
        if let Some(prompt_label) = def.prompt {
            self.clear_cmdline();
            let src = self.panels[side].provider.source();
            let (title, label, hint) = match (src, key) {
                (Source::Files, 7) => {
                    let dir = self.panels[side]
                        .provider
                        .current_dir()
                        .map(|p| crate::provider::sanitize(&p.display().to_string()))
                        .unwrap_or_default();
                    (
                        "New Folder".to_string(),
                        format!("Create inside {dir}"),
                        "Enter folder name (nested paths like a/b/c allowed)".to_string(),
                    )
                }
                (Source::Network, 5) => (
                    "Mount Network Share".to_string(),
                    "Share path or URL".to_string(),
                    r"WSL: \\server\share · Linux: smb://server/share or nfs://host/export"
                        .to_string(),
                ),
                (Source::Kubernetes, _) if def.label == "Scale" => {
                    let target = self.panels[side]
                        .provider
                        .items()
                        .get(idx)
                        .map(|i| crate::provider::sanitize(&i.name))
                        .unwrap_or_else(|| "workload".into());
                    (
                        "Scale Workload".to_string(),
                        format!("Replicas for {target}"),
                        "Enter replica count (0..100)".to_string(),
                    )
                }
                _ => (
                    def.label.to_string(),
                    prompt_label.trim_end_matches([' ', ':']).to_string(),
                    "Enter value · Enter confirm · Esc cancel".to_string(),
                ),
            };
            self.popup = Some(Popup::Input {
                side,
                title,
                label,
                hint,
                value: String::new(),
                cursor: 0,
                action: InputAction::Provider { item, key },
            });
            return;
        }
        self.perform(side, idx, key, None);
    }

    /// F3, owned by the shell: syntax-highlighted file viewer on regular files,
    /// otherwise the provider's cheap details plus the expensive extras.
    pub(super) fn show_info(&mut self) {
        if let Some(loc) = self.panels[self.active]
            .provider
            .search_location(self.panels[self.active].cursor)
        {
            let p = &self.panels[self.active];
            let rows = p.provider.details(p.cursor);
            let q = (!loc.query.is_empty()).then_some(loc.query.as_str());
            let fv = crate::viewer::FileView::open_at_line(
                loc.path,
                rows,
                loc.line,
                q,
                loc.regex,
                loc.case_sensitive,
                loc.whole_word,
            );
            self.popup = Some(Popup::FileView(Box::new(fv)));
            return;
        }
        if let Some(path) = self.selected_file_path() {
            let p = &self.panels[self.active];
            let rows = p.provider.details(p.cursor);
            let fv = crate::viewer::FileView::open(path, rows);
            self.popup = Some(Popup::FileView(Box::new(fv)));
            return;
        }
        let p = &self.panels[self.active];
        if p.provider.source() == Source::Agent {
            let rows = p.provider.details(0);
            self.popup = Some(Popup::Info {
                title: "Agent".into(),
                rows,
            });
            return;
        }
        let Some(item) = p
            .provider
            .items()
            .get(p.cursor)
            .filter(|_| p.has_selection())
        else {
            self.error(anyhow::anyhow!("nothing selected"));
            return;
        };
        let title = item.name.clone();
        let mut rows = p.provider.details(p.cursor);
        rows.extend(p.provider.extra_details(p.cursor));
        self.popup = Some(Popup::Info { title, rows });
    }

    pub(super) fn open_models_picker(&mut self) {
        let cached = self.probe.llm_models();
        let res = if !cached.is_empty() {
            Ok(cached)
        } else {
            crate::llm::list_models(&self.config.llm_url, Duration::from_secs(2))
        };
        match res {
            Ok(models) if models.is_empty() => {
                self.error(anyhow::anyhow!(
                    "{} returned no models (check Ctrl+S Settings)",
                    self.config.llm_url
                ));
            }
            Ok(models) => {
                let selected = models
                    .iter()
                    .position(|m| m == self.config.llm_model.trim())
                    .unwrap_or(0);
                self.popup = Some(Popup::Models { models, selected });
            }
            Err(e) => self.error(anyhow::anyhow!("Cannot reach LLM endpoint: {e:#}")),
        }
    }

    pub fn open_bench_board(&mut self, side: usize) {
        self.popup = Some(Popup::Bench {
            side,
            selected: 0,
            sort: BenchSort::Score,
            status: None,
            batch_pick: false,
        });
    }

    pub fn sorted_bench_results(
        &self,
        side: usize,
        sort: BenchSort,
    ) -> Vec<crate::llm::BenchResult> {
        let mut rows = self.panels[side]
            .provider
            .bench_results()
            .unwrap_or(&[])
            .to_vec();
        rows.sort_by(|a, b| {
            let a_ok = a.error.is_none();
            let b_ok = b.error.is_none();
            let primary = b_ok.cmp(&a_ok).then_with(|| (b.runs > 1).cmp(&(a.runs > 1)));
            match sort {
                BenchSort::Score => primary
                    .then_with(|| b.quality_pct().total_cmp(&a.quality_pct()))
                    .then_with(|| b.tool_total.cmp(&a.tool_total))
                    .then_with(|| {
                        b.decode_tps
                            .unwrap_or(0.0)
                            .total_cmp(&a.decode_tps.unwrap_or(0.0))
                    }),
                BenchSort::Decode => primary
                    .then_with(|| {
                        b.decode_tps
                            .unwrap_or(0.0)
                            .total_cmp(&a.decode_tps.unwrap_or(0.0))
                    })
                    .then_with(|| b.quality_pct().total_cmp(&a.quality_pct())),
                BenchSort::Prefill => primary
                    .then_with(|| {
                        b.prompt_tps
                            .unwrap_or(0.0)
                            .total_cmp(&a.prompt_tps.unwrap_or(0.0))
                    })
                    .then_with(|| b.quality_pct().total_cmp(&a.quality_pct())),
                BenchSort::Ttft => primary
                    .then_with(|| {
                        a.ttft_ms
                            .unwrap_or(u64::MAX)
                            .cmp(&b.ttft_ms.unwrap_or(u64::MAX))
                    })
                    .then_with(|| b.quality_pct().total_cmp(&a.quality_pct())),
                BenchSort::Vram => primary
                    .then_with(|| {
                        a.vram_used_mib
                            .unwrap_or(u64::MAX)
                            .cmp(&b.vram_used_mib.unwrap_or(u64::MAX))
                    })
                    .then_with(|| b.quality_pct().total_cmp(&a.quality_pct())),
            }
        });
        rows
    }

    pub(super) fn trigger_full_bench(&mut self, armed: Option<Armed>) {
        let side = self.active;
        let this = Armed {
            side,
            item: "agent:full-bench".into(),
            key: 7,
        };
        if armed.as_ref() == Some(&this) {
            if let Err(e) = self.panels[side].provider.start_full_bench() {
                self.error(e);
            }
            return;
        }
        let model = crate::provider::sanitize(if self.config.llm_model.trim().is_empty() {
            crate::llm::DEFAULT_LLM_MODEL
        } else {
            self.config.llm_model.trim()
        });
        self.message_error(format!(
            "WARNING: Full Bench (3× avg) clears current chat & graph and runs {model} 3 times — Shift+F7 again to start (any other key cancels)"
        ));
        self.armed = Some(this);
    }

    pub(super) fn start_batch_bench_all(&mut self, side: usize, runs_per_model: usize) {
        let cached = self.probe.llm_models();
        let res = if !cached.is_empty() {
            Ok(cached)
        } else {
            crate::llm::list_models(&self.config.llm_url, Duration::from_secs(2))
        };
        match res {
            Ok(models) => {
                if let Err(e) = self.panels[side]
                    .provider
                    .start_batch_bench(models, runs_per_model)
                {
                    self.error(e);
                }
            }
            Err(e) => self.error(anyhow::anyhow!("Cannot reach LLM endpoint: {e:#}")),
        }
    }

    pub fn export_bench_report(&self, side: usize, sort: BenchSort) -> Result<String> {
        let rows = self.sorted_bench_results(side, sort);
        if rows.is_empty() {
            anyhow::bail!("No benchmark results to export yet");
        }
        let dir = self.panels[1 - side]
            .provider
            .current_dir()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.panels[side].last_dir.clone());
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
        let md_path = dir.join(format!("rusty-bench-{stamp}.md"));
        let json_path = dir.join(format!("rusty-bench-{stamp}.json"));

        let detail = self.panels[side].provider.agent_detail();
        let mut hw_json = serde_json::Map::new();
        let mut md = String::new();
        md.push_str("# Rusty Commander — Local LLM Benchmark Report\n\n");
        md.push_str(&format!(
            "- **Endpoint:** `{}`\n- **Sorted by:** {}\n- **Generated:** {}\n",
            self.config.llm_url,
            sort.label(),
            chrono::Utc::now().to_rfc3339()
        ));
        if let Some(d) = &detail {
            let bw_gbs = d.gpu.as_ref().and_then(|g| g.mem_bw_gbs).or(d.hw.peak_mem_bw_gbs);
            let mclk = d.gpu.as_ref().and_then(|g| g.mem_clock_mhz);
            let sclk = d.gpu.as_ref().and_then(|g| g.clock_mhz);
            let is_unified = d.gpu.as_ref().is_some_and(|g| g.mem_label == "GTT");
            if let Some(g) = &d.gpu {
                md.push_str(&format!(
                    "- **GPU:** {} ({:.1}/{:.1} GiB {})\n",
                    g.name,
                    g.vram_used as f64 / (1024.0 * 1024.0 * 1024.0),
                    g.vram_total as f64 / (1024.0 * 1024.0 * 1024.0),
                    g.mem_label
                ));
                hw_json.insert("gpu".into(), serde_json::json!(g.name));
                hw_json.insert("mem_pool".into(), serde_json::json!(g.mem_label));
            }
            let mut mem_parts = Vec::new();
            if let Some(bw) = bw_gbs {
                mem_parts.push(format!("~{bw:.0} GB/s"));
                hw_json.insert("peak_mem_bw_gbs".into(), serde_json::json!(bw));
            }
            if let Some(m) = mclk {
                mem_parts.push(format!("MCLK {m} MHz"));
                hw_json.insert("mem_clock_mhz".into(), serde_json::json!(m));
            }
            if let Some(s) = sclk {
                mem_parts.push(format!("SCLK {s} MHz"));
                hw_json.insert("gpu_clock_mhz".into(), serde_json::json!(s));
            }
            if !mem_parts.is_empty() {
                md.push_str(&format!("- **Memory BW / Speed:** {}\n", mem_parts.join(" · ")));
            }
            if !d.hw.cpu_model.is_empty() || d.hw.ram_total_gib > 0.0 {
                let ram_lbl = if is_unified { "Unified" } else { "RAM" };
                md.push_str(&format!(
                    "- **Host:** {} · {:.0} GiB {}\n",
                    d.hw.cpu_model, d.hw.ram_total_gib, ram_lbl
                ));
                if !d.hw.cpu_model.is_empty() {
                    hw_json.insert("cpu".into(), serde_json::json!(d.hw.cpu_model));
                }
                if d.hw.ram_total_gib > 0.0 {
                    hw_json.insert("ram_total_gib".into(), serde_json::json!(d.hw.ram_total_gib));
                }
            }
        }
        md.push('\n');
        md.push_str("| Model | Score | Decode | Prefill | TTFT | VRAM | Runs | Status |\n");
        md.push_str("|---|---:|---:|---:|---:|---:|---:|---|\n");
        for r in &rows {
            let score = format!("{}/{} ({:.0}%)", r.tool_passed, r.tool_total, r.quality_pct());
            let dec = r
                .decode_tps
                .map_or_else(|| "—".into(), |v| format!("{v:.1} tok/s"));
            let pre = r
                .prompt_tps
                .map_or_else(|| "—".into(), |v| format!("{v:.0} tok/s"));
            let ttft = r.ttft_ms.map_or_else(|| "—".into(), |m| format!("{m} ms"));
            let vram = r
                .vram_used_mib
                .map_or_else(|| "—".into(), |m| format!("{:.1} GiB", m as f64 / 1024.0));
            let runs = r.runs.max(1);
            let st = r.error.as_deref().unwrap_or("ok");
            md.push_str(&format!(
                "| `{}` | {} | {} | {} | {} | {} | {} | {} |\n",
                r.model, score, dec, pre, ttft, vram, runs, st
            ));
        }

        let write_new = |path: &Path, body: &[u8]| -> Result<()> {
            use std::io::Write;
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o644).custom_flags(libc::O_NOFOLLOW);
            }
            let mut f = opts.open(path)?;
            f.write_all(body)?;
            Ok(())
        };

        write_new(&md_path, md.as_bytes())?;
        let json_payload = serde_json::json!({
            "endpoint": self.config.llm_url,
            "sorted_by": sort.label(),
            "generated_at": chrono::Utc::now().to_rfc3339(),
            "hardware": hw_json,
            "results": rows,
        });
        let json_body = serde_json::to_string_pretty(&json_payload)?;
        write_new(&json_path, json_body.as_bytes())?;
        Ok(format!(
            "Exported {} & {}",
            md_path
                .file_name()
                .map_or_else(String::new, |n| n.to_string_lossy().into_owned()),
            json_path
                .file_name()
                .map_or_else(String::new, |n| n.to_string_lossy().into_owned())
        ))
    }

    pub(super) fn workspace_ctx(&self) -> crate::tools::WorkspaceCtx {
        let other = &self.panels[self.other()];
        let default_dir = other
            .provider
            .current_dir()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| other.last_dir.clone());
        let describe = |side: usize| {
            let p = &self.panels[side];
            let label = p.provider.source().label();
            match p.provider.current_dir() {
                Some(d) => format!("{label} at {}", d.display()),
                None => label.to_string(),
            }
        };
        let llm = self.panels[self.active]
            .provider
            .agent_detail()
            .map(|d| crate::tools::LlmStatusCtx {
                url: d.url.to_string(),
                model: d.model,
                turns: d.turns,
                last_tps: d.last_tps,
                avg_tps: d.avg_tps,
                peak_tps: d.peak_tps,
                last_prompt_tps: d.last_prompt_tps,
                last_ttft_ms: d.last_ttft_ms,
                session_prompt_tokens: d.session_prompt_tokens,
                session_completion_tokens: d.session_completion_tokens,
                last_ctx_tokens: d.last_ctx_tokens,
                ctx_limit: d.ctx_limit,
                tool_readonly: d.tool_readonly,
                tool_approved: d.tool_approved,
                tool_denied: d.tool_denied,
                bench_results: d.bench_results.to_vec(),
            })
            .unwrap_or_else(|| crate::tools::LlmStatusCtx {
                url: self.config.llm_url.clone(),
                model: self.config.llm_model.clone(),
                ..Default::default()
            });
        crate::tools::WorkspaceCtx {
            host: self.host.clone(),
            default_dir,
            left_summary: describe(0),
            right_summary: describe(1),
            active_side: self.active,
            use_trash: self.config.use_trash,
            caps: self.probe.get(),
            llm,
        }
    }

    pub(super) fn perform(&mut self, side: usize, idx: usize, key: u8, input: Option<&str>) {
        let target = self.panels[1 - side]
            .provider
            .current_dir()
            .map(Path::to_path_buf);
        let ctx = ActionCtx {
            target_dir: target.as_deref(),
            input,
            dest: None,
            overwrite: false,
        };
        let r = self.panels[side].provider.perform(key, idx, &ctx);
        self.land(side, r);
    }

    /// What an action came back with: an outcome to apply, or an error to show.
    pub(crate) fn land(&mut self, side: usize, r: Result<Outcome>) {
        match r {
            Ok(o) => self.apply_outcome(side, o),
            Err(e) => {
                self.error(e);
                // A failed action may still have changed things (half a copy).
                self.refresh_quiet();
            }
        }
    }

    pub(super) fn apply_outcome(&mut self, side: usize, o: Outcome) {
        match o {
            Outcome::Done(msg) => {
                self.refresh_all();
                // Show action completions in the auto-expiring headline bar so `agent>` / shell
                // prompts on the command line are never hijacked indefinitely.
                self.verdict(msg, false);
            }
            Outcome::Info { title, rows } => self.popup = Some(Popup::Info { title, rows }),
            Outcome::RunInTerminal(run) => self.pending_terminal = Some(run),
            Outcome::Job(spec) => self.jobs.spawn(side, spec),
            Outcome::DurableJob { label, spec } => self.spawn_durable(label, spec),
            Outcome::OpenShare(raw) => {
                if let Some(share) = crate::net::parse(&raw) {
                    self.open_share(share);
                } else {
                    self.message_error(format!(
                        "Not a share path: {}",
                        crate::provider::sanitize(&raw)
                    ));
                }
            }
            Outcome::OpenSearch => self.open_search_dialog(),
        }
    }

    pub(crate) fn spawn_durable(&mut self, label: String, spec: DurableSpec) {
        match durable_jobs::spawn_detached(self.durable.dir(), &label, spec) {
            Ok(job) => {
                self.durable.note_spawned(job);
                self.verdict(format!("Started durable job: {label} (F2 → Jobs)"), false);
            }
            Err(e) => self.error(e),
        }
    }

    /// Called from the event loop: land finished jobs, then refresh panels that are due.
    pub fn tick(&mut self) {
        self.probe.tick();
        if self.armed.is_none()
            && !self.quit_armed
            && self
                .message
                .as_ref()
                .is_some_and(|m| m.at.elapsed() >= MESSAGE_TTL)
        {
            self.message = None;
        }
        let landed_durable = self.durable.poll();
        if !landed_durable.is_empty() {
            for (msg, is_err) in landed_durable {
                self.verdict(msg, is_err);
            }
            self.refresh_quiet();
        }
        for landed in self.jobs.pump() {
            match landed {
                Landed::Verdict => {
                    if self.armed.is_none() && !self.quit_armed {
                        self.message = None;
                    }
                    self.refresh_quiet();
                }
                Landed::Terminal(run) => self.pending_terminal = Some(run),
                Landed::AskDelete(plan) => {
                    if !matches!(self.popup, Some(Popup::Approve { .. })) {
                        self.message = None;
                        self.popup = Some(Popup::Delete(*plan));
                    }
                }
            }
        }
        let mut mutated = false;
        if self.active != self.last_active_seen {
            self.last_active_seen = self.active;
            if self.theme.rich {
                self.focus_anim = Some(Instant::now());
            }
        }
        let popup_open = self.popup.is_some();
        if popup_open && !self.last_popup_seen {
            if self.theme.rich {
                self.popup_anim = Some(Instant::now());
            }
        } else if !popup_open {
            self.popup_anim = None;
        }
        self.last_popup_seen = popup_open;
        for side in 0..2 {
            self.panels[side].poll();
            if let Some(hits) = self.panels[side].provider.search_hit_count() {
                self.last_search_hits = hits;
            }
            if let Some((text, error)) = self.panels[side].provider.take_bench_verdict() {
                self.top_bench_dirty = true;
                self.message = None;
                self.jobs.verdict = Some(crate::jobs::Verdict {
                    text,
                    error,
                    at: Instant::now(),
                });
            }
            if self.panels[side].provider.take_mutated() {
                mutated = true;
            }
            let visible = self.layout == Layout::Split || side == self.active;
            let p = &mut self.panels[side];
            let due = p.provider.streaming()
                || self
                    .config
                    .refresh
                    .interval(p.provider.refresh_every())
                    .is_some_and(|every| p.last_refresh.elapsed() >= every);
            if visible && due {
                if self.panels[side].provider.source() == Source::Dashboard {
                    self.refresh_top_bench_if_dirty();
                    let last_dir = self.panels[side].last_dir.clone();
                    let live = self.dash_live_state_for_dir(&last_dir);
                    let caps = self.probe.get();
                    self.panels[side].provider.sync_dashboard(&caps, &self.config, &live);
                }
                // A background refresh that fails stays quiet: the next one may work, and an
                // error popping up while you type is worse than a stale row for two seconds.
                let _ = self.panels[side].refresh();
            }
        }
        if let Some(saved) = &mut self.saved_agent {
            saved.poll();
            if let Some((text, error)) = saved.take_bench_verdict() {
                self.top_bench_dirty = true;
                self.message = None;
                self.jobs.verdict = Some(crate::jobs::Verdict {
                    text,
                    error,
                    at: Instant::now(),
                });
            }
            if saved.take_mutated() {
                mutated = true;
            }
        }
        if mutated {
            self.refresh_quiet();
        }
        // Check TTL expiry if an ephemeral approval modal is currently open.
        // Paused gated actions stay inline in the Agent chat until the operator opens the gate
        // via Enter / F6 (so they can read the explanation & file preview first).
        if let Some(Popup::Approve { side, approval, .. }) = &self.popup
            && approval.is_expired()
        {
            let side = *side;
            let name = crate::provider::sanitize(&approval.tool_name);
            self.popup = None;
            self.panels[side].provider.resolve_approval(false, true);
            self.message_error(format!("Approval expired for `{name}` (TTL elapsed)"));
        }
    }

    pub(super) fn open_agent_gate(&mut self, side: usize) {
        if let Some(approval) = self.panels[side].provider.open_pending_approval() {
            self.popup = Some(Popup::Approve {
                side,
                approval: Box::new(approval),
                scroll: 0,
            });
        }
    }

    /// The row the armed verb points at, if it is still in this panel.
    pub fn armed_row(&self, side: usize) -> Option<usize> {
        let a = self.armed.as_ref().filter(|a| a.side == side)?;
        self.panels[side].index_of(&a.item)
    }

    pub(super) fn apply_nav(&mut self, r: Result<Nav>) {
        match r {
            Ok(Nav::Stay) => {}
            Ok(Nav::Moved(i)) => {
                let p = &mut self.panels[self.active];
                // A new listing (another folder): yesterday's filter and marks mean nothing.
                p.new_listing();
                p.cursor = i;
                p.state = TableState::default();
                p.clamp();
                if let Some(d) = p.provider.current_dir() {
                    p.last_dir = d.to_path_buf();
                }
            }
            Ok(Nav::Outcome(o)) => self.apply_outcome(self.active, o),
            Ok(Nav::OpenShare(unc)) => match crate::net::parse(&unc) {
                Some(share) => self.open_share(share),
                None => self.error(anyhow::anyhow!("not a share: {unc}")),
            },
            Ok(Nav::OpenFiles { dir, select }) => {
                if let Err(e) = self.open_files(self.active, dir, select) {
                    self.error(e);
                }
            }
            Err(e) => self.error(e),
        }
    }

    /// Automatically stays still on Linux VT / serial / ASCII consoles to avoid high-FPS redraws.
    pub fn ticker_moving(&self) -> bool {
        !self.theme.limited_font
            && !self.jobs.visible()
            && self.durable.running.is_empty()
            && self.active_bench_progress().is_none()
            && self.active_tool_progress().is_none()
            && !self.has_active_gate()
            && self.config.headline == crate::config::Headline::Scroll
    }

    /// Why `src` cannot be shown here, if it cannot. Unknown (still probing) is allowed:
    /// the provider then reports its own error if it really fails.
    pub fn unavailable(&self, src: Source) -> Option<String> {
        match src.needs(&self.probe.get()) {
            Some(Cap::Missing(why)) => Some(why.clone()),
            _ => None,
        }
    }

    pub fn switch_source(&mut self, side: usize, src: Source) -> Result<()> {
        if let Some(why) = self.unavailable(src) {
            anyhow::bail!("{}: {why}", src.label());
        }
        if self.panels[side].provider.source() == src {
            return Ok(());
        }
        if let Some(hits) = self.panels[side].provider.search_hit_count() {
            self.last_search_hits = hits;
        }
        if let Some(d) = self.panels[side].provider.current_dir() {
            self.panels[side].last_dir = d.to_path_buf();
        }
        let last_dir = self.panels[side].last_dir.clone();
        if src == Source::Dashboard {
            self.refresh_top_bench_if_dirty();
        }
        let provider: Box<dyn Provider> = match src {
            Source::Dashboard => {
                let mut d = DashboardProvider::new(&self.host);
                let live = self.dash_live_state_for_dir(&last_dir);
                d.sync_dashboard(&self.probe.get(), &self.config, &live);
                Box::new(d)
            }
            Source::Files => Box::new(FilesProvider::new(last_dir.clone())?),
            Source::Jobs => Box::new(JobsProvider::with_dir(self.durable.dir().to_path_buf())?),
            Source::Network => Box::new(NetworkProvider::new(self.shares_file.clone())?),
            Source::Apps => Box::new(AppsProvider::new()?),
            Source::Services => Box::new(ServicesProvider::new()?),
            Source::Performance => Box::new(PerfProvider::new()?),
            Source::Containers => Box::new(ContainersProvider::new()?),
            Source::Kubernetes => Box::new(KubeProvider::new()?),
            Source::Processes => Box::new(ProcessesProvider::new()?),
            Source::Agent => self
                .saved_agent
                .take()
                .unwrap_or_else(|| Box::new(AgentProvider::new(&self.config))),
            Source::Find => Box::new(FindProvider::empty(last_dir)),
        };
        let panel = &mut self.panels[side];
        let mut provider = provider;
        if provider.configure(&self.config) {
            provider.refresh()?;
        }
        let old = std::mem::replace(&mut panel.provider, provider);
        if old.source() == Source::Agent {
            self.saved_agent = Some(old);
        }
        panel.cursor = 0;
        panel.fit_cursor();
        panel.state = TableState::default();
        panel.new_listing();
        Ok(())
    }

    fn dash_live_state_for_dir(&self, cwd: &Path) -> crate::provider::dashboard::DashLiveState {
        let (jobs_active, jobs_done, jobs_running_label) = self.durable.summary();
        let llm_models_count = self.probe.llm_models().len();
        let llm_model_missing = self.is_llm_model_missing();
        let llm_top_bench = self.top_bench_cache.clone();
        let live_hits = self
            .panels
            .iter()
            .find_map(|p| p.provider.search_hit_count())
            .unwrap_or(self.last_search_hits);
        let last_search = self
            .last_search
            .as_ref()
            .map(|s| (s.query.clone(), live_hits));
        crate::provider::dashboard::DashLiveState {
            cwd: cwd.to_path_buf(),
            llm_models_count,
            llm_model_missing,
            llm_top_bench,
            jobs_active,
            jobs_done,
            jobs_running_label,
            last_search,
        }
    }

    /// Capture the current workspace (panels, folders, active side, layout) for session restore.
    pub fn snapshot_session(&self) -> crate::session::WorkspaceSession {
        let snap = |side: usize| {
            let p = &self.panels[side];
            let last_dir = p
                .provider
                .current_dir()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| p.last_dir.clone());
            let cursor_key = p.key_at(p.cursor).filter(|k| k != "loading");
            crate::session::PanelSnapshot {
                source: crate::session::source_to_key(p.provider.source()).to_string(),
                last_dir,
                cursor_key,
            }
        };
        crate::session::WorkspaceSession {
            left: snap(0),
            right: snap(1),
            active: self.active,
            layout: crate::settings::layout_pref_from(self.layout),
        }
    }

    /// Persist the current workspace to `session_file` when `restore_session` is enabled.
    pub fn save_session(&self) {
        if !self.config.restore_session {
            return;
        }
        if let Some(path) = &self.session_file {
            let _ = crate::session::save(path, &self.snapshot_session());
        }
    }

    /// Restore panels, folders, active side, and layout from `path` when `restore_session` is on.
    /// Any vanished folder or unavailable provider falls back silently to `Files`.
    /// Returns `true` if a saved session was loaded.
    pub fn restore_session_from(&mut self, path: &Path) -> bool {
        if !self.config.restore_session {
            return false;
        }
        let Some(session) = crate::session::load(path) else {
            return false;
        };
        for (side, snap) in [(0usize, &session.left), (1usize, &session.right)] {
            let dir_ok = std::fs::metadata(&snap.last_dir).is_ok_and(|m| m.is_dir());
            if dir_ok {
                self.panels[side].last_dir = snap.last_dir.clone();
            }
            let src = crate::session::source_from_key(&snap.source).unwrap_or(Source::Files);
            if src == Source::Files {
                if dir_ok {
                    let _ = self.open_files(side, snap.last_dir.clone(), snap.cursor_key.clone());
                } else if let Some(key) = &snap.cursor_key
                    && let Some(i) = self.panels[side].index_of(key)
                {
                    self.panels[side].cursor = i;
                    self.panels[side].fit_cursor();
                }
            } else if self.switch_source(side, src).is_ok() {
                if let Some(key) = &snap.cursor_key
                    && let Some(i) = self.panels[side].index_of(key)
                {
                    self.panels[side].cursor = i;
                    self.panels[side].fit_cursor();
                }
            } else if dir_ok {
                let _ = self.open_files(side, snap.last_dir.clone(), None);
            }
        }
        self.active = session.active.min(1);
        self.last_active_seen = self.active;
        self.layout = layout_from(session.layout);
        true
    }

    /// Toggle the 2.0 Dashboard grid on the active panel (or return to the previous view).
    pub fn toggle_dashboard(&mut self) {
        if self.panels[self.active].provider.source() == Source::Dashboard {
            let (prev_src, prev_layout) = self
                .dash_return
                .take()
                .unwrap_or((Source::Files, layout_from(self.config.layout)));
            let target = if prev_src == Source::Dashboard {
                Source::Files
            } else {
                prev_src
            };
            let _ = self.switch_source(self.active, target);
            self.layout = prev_layout;
        } else {
            let prev_src = self.panels[self.active].provider.source();
            let prev_layout = self.layout;
            if self.switch_source(self.active, Source::Dashboard).is_ok() {
                self.dash_return = Some((prev_src, prev_layout));
                self.layout = Layout::Full;
            }
        }
    }

    /// Open a panel selected from a Dashboard card; restores Split/configured layout when leaving Full.
    pub fn open_from_dashboard(&mut self, target: Source) {
        let was_full = self.layout == Layout::Full;
        match self.switch_source(self.active, target) {
            Ok(()) => {
                self.dash_return = None;
                if was_full {
                    let next = layout_from(self.config.layout);
                    self.layout = if next == Layout::Full && target != Source::Agent {
                        Layout::Split
                    } else {
                        next
                    };
                }
            }
            Err(e) => self.error(e),
        }
    }

    pub fn refresh_all(&mut self) {
        for i in 0..2 {
            if let Err(e) = self.panels[i].refresh() {
                self.error(e);
            }
        }
    }

    /// Refresh without replacing an error message that is already showing.
    pub(super) fn refresh_quiet(&mut self) {
        for p in &mut self.panels {
            let _ = p.refresh();
        }
    }

    /// Back from running something in the terminal: the world may have changed.
    /// If the action came with a check, its verdict replaces the exit-code line, which only
    /// says the command ended.
    ///
    /// The check runs *before* the panels are re-read: a check may change things itself
    /// (removing an untouched launcher copy), and a listing read in between would show
    /// something that no longer exists.
    pub fn after_terminal(&mut self, result: String, verify: Option<Verify>) {
        let checked = verify.map(|v| v());
        // A share that was being mounted opens only once the check says it is there.
        if let Some(dir) = self.after_open.take()
            && matches!(checked, Some(Ok(_)))
            && let Err(e) = self.open_files(self.active, dir, None)
        {
            self.error(e);
        }
        self.refresh_quiet();
        // A checked outcome is an action's verdict: it goes where job verdicts go.
        let (text, error) = match checked {
            Some(Ok(msg)) => (msg, false),
            Some(Err(e)) => (format!("{e:#}"), true),
            None => {
                self.verdict(result, false);
                return;
            }
        };
        self.jobs.verdict = Some(crate::jobs::Verdict {
            text,
            error,
            at: Instant::now(),
        });
    }
}

