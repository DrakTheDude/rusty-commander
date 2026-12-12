//! App state and key handling. No terminal in here: keys go in, state and `pending_terminal`
//! come out, so every path a finger can take is testable with a `TestBackend`.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::Result;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::widgets::TableState;

use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Position, Rect};

use crate::caps::{Cap, Caps, Probe};
use crate::config::{Config, Store};
use crate::durable_jobs::{self, DurableMonitor, DurableSpec};
use crate::history::History;
use crate::jobs::{Jobs, Landed};
use crate::provider::agent::AgentProvider;
use crate::provider::apps::AppsProvider;
use crate::provider::containers::ContainersProvider;
use crate::provider::files::FilesProvider;
use crate::provider::find::FindProvider;
use crate::provider::jobs_panel::JobsProvider;
use crate::provider::kube::KubeProvider;
use crate::provider::network::NetworkProvider;
use crate::provider::perf::PerfProvider;
use crate::provider::processes::ProcessesProvider;
use crate::provider::services::ServicesProvider;
use crate::provider::{ActionCtx, Nav, Outcome, Provider, Source, TerminalRun, Verb, Verify};
use crate::settings::{SettingsState, layout_from};
use crate::theme::Theme;

pub struct Panel {
    pub provider: Box<dyn Provider>,
    pub cursor: usize,
    pub state: TableState,
    /// Where a Files provider goes back to after the panel showed something else.
    pub last_dir: PathBuf,
    last_refresh: Instant,
    /// F10 Search: only rows whose name contains this (any case) are shown. Empty = all.
    /// The cursor stays an index into the provider's items; the filter only hides rows.
    pub filter: String,
    /// Typing into the filter right now (the command line shows it).
    pub searching: bool,
    /// Marked rows (Insert, Shift+arrows, + - *), by item key. F-keys that take several
    /// items act on these instead of the cursor row.
    pub marks: std::collections::HashSet<String>,
}

impl Panel {
    fn new(provider: Box<dyn Provider>, last_dir: PathBuf) -> Self {
        Self {
            provider,
            cursor: 0,
            state: TableState::default(),
            last_dir,
            last_refresh: Instant::now(),
            filter: String::new(),
            searching: false,
            marks: Default::default(),
        }
    }

    /// A row that can carry a mark: not `..`, not a section header.
    pub fn markable(&self, idx: usize) -> bool {
        use crate::provider::ItemKind::{Header, Up};
        self.provider
            .items()
            .get(idx)
            .is_some_and(|i| !matches!(i.kind, Up | Header))
    }

    pub fn toggle_mark(&mut self, idx: usize) {
        if !self.markable(idx) {
            return;
        }
        let k = self.provider.items()[idx].key.clone();
        if !self.marks.remove(&k) {
            self.marks.insert(k);
        }
    }

    /// Marked rows in listing order.
    pub fn marked(&self) -> Vec<usize> {
        (0..self.provider.items().len())
            .filter(|&i| self.marks.contains(&self.provider.items()[i].key))
            .collect()
    }

    /// `+` / `-` with a pattern (as Ctrl+F reads it: `*.txt`, or part of a name), among the
    /// rows on screen. Returns how many changed.
    pub fn mark_matching(&mut self, pattern: &str, on: bool) -> usize {
        let keys: Vec<String> = self
            .visible()
            .into_iter()
            .filter(|&i| self.markable(i))
            .map(|i| &self.provider.items()[i])
            .filter(|it| crate::provider::find::name_matches(pattern, &it.name))
            .map(|it| it.key.clone())
            .collect();
        keys.into_iter()
            .filter(|k| {
                if on {
                    self.marks.insert(k.clone())
                } else {
                    self.marks.remove(k)
                }
            })
            .count()
    }

    /// `*`: marked rows on screen become unmarked and the rest marked.
    pub fn invert_marks(&mut self) {
        for i in self.visible() {
            self.toggle_mark(i);
        }
    }

    /// Marks follow keys: drop the ones whose item is gone.
    fn prune_marks(&mut self) {
        if self.marks.is_empty() {
            return;
        }
        let present: std::collections::HashSet<&String> =
            self.provider.items().iter().map(|i| &i.key).collect();
        self.marks.retain(|k| present.contains(k));
    }

    /// Does the row pass the filter? ".." always does: the way out stays on screen.
    pub fn matches(&self, idx: usize) -> bool {
        let Some(item) = self.provider.items().get(idx) else {
            return false;
        };
        if item.kind == crate::provider::ItemKind::Header {
            return self.filter.is_empty(); // section titles mean nothing in a filtered list
        }
        self.filter.is_empty()
            || item.kind == crate::provider::ItemKind::Up
            || item
                .name
                .to_lowercase()
                .contains(&self.filter.to_lowercase())
    }

    /// Row numbers (provider indices) on screen, in order.
    pub fn visible(&self) -> Vec<usize> {
        (0..self.provider.items().len())
            .filter(|&i| self.matches(i))
            .collect()
    }

    /// Rows the cursor may rest on: shown, and not a section header.
    pub fn selectable(&self) -> Vec<usize> {
        self.visible()
            .into_iter()
            .filter(|&i| self.provider.items()[i].kind != crate::provider::ItemKind::Header)
            .collect()
    }

    /// Is there an item under the cursor that the person can see? Acting on a row the filter
    /// hides would act on something not on screen.
    pub fn has_selection(&self) -> bool {
        self.filter.is_empty() || self.matches(self.cursor)
    }

    /// After the filter or the listing changed: if the cursor's row is hidden, go to the
    /// first row that is shown.
    fn fit_cursor(&mut self) {
        let ok = self.selectable();
        if !ok.contains(&self.cursor)
            && let Some(&next) = ok.iter().find(|&&i| i > self.cursor).or(ok.first())
        {
            self.cursor = next;
        }
    }

    /// While typing: put the cursor on the first real match, unless it is already on one.
    /// ("..") always passes the filter, so without this the cursor would sit on it.
    fn jump_to_match(&mut self) {
        let up = |p: &Self, i: usize| p.provider.items()[i].kind == crate::provider::ItemKind::Up;
        if self.filter.is_empty() || (self.matches(self.cursor) && !up(self, self.cursor)) {
            self.fit_cursor();
            return;
        }
        if let Some(i) = self.visible().into_iter().find(|&i| !up(self, i)) {
            self.cursor = i;
        } else {
            self.fit_cursor();
        }
    }

    fn clear_filter(&mut self) {
        self.filter.clear();
        self.searching = false;
    }

    /// A new listing (another folder or source): old marks mean nothing in it.
    fn new_listing(&mut self) {
        self.clear_filter();
        self.marks.clear();
    }

    fn key_at(&self, idx: usize) -> Option<String> {
        self.provider.items().get(idx).map(|i| i.key.clone())
    }

    pub fn index_of(&self, key: &str) -> Option<usize> {
        self.provider.items().iter().position(|i| i.key == key)
    }

    /// Re-read, keeping the cursor on the same item (by key) rather than the same row number.
    fn refresh(&mut self) -> Result<()> {
        let keep = self.key_at(self.cursor);
        let r = self.provider.refresh();
        self.last_refresh = Instant::now();
        if let Some(i) = keep.and_then(|k| self.index_of(&k)) {
            self.cursor = i;
        }
        self.clamp();
        self.fit_cursor();
        self.prune_marks();
        r
    }

    fn clamp(&mut self) {
        let n = self.provider.items().len();
        self.cursor = self.cursor.min(n.saturating_sub(1));
    }
}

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
const SETTINGS_SIDE: usize = usize::MAX;
/// The same for list popups (F2, Alt+F8).
const POPUP_SIDE: usize = usize::MAX - 1;

/// Two clicks on one row within this are a double click (desktops default to 400–500 ms).
pub const DOUBLE_CLICK: Duration = Duration::from_millis(400);

/// `PendingPrompt::key` for Ctrl+F: the answer starts a search, not a provider action.
pub const FIND_PROMPT: u8 = 0;
/// `PendingPrompt::key` for `+` and `-`: mark or unmark by pattern.
pub const MARK_PROMPT: u8 = 250;
pub const UNMARK_PROMPT: u8 = 251;
/// `Armed::item` when a destructive key is armed on the marked rows rather than one row.
pub const MARKED: &str = "\0marked";

#[derive(Clone, Debug)]
pub struct PendingPrompt {
    pub side: usize,
    pub item: Option<String>,
    pub key: u8,
    pub label: &'static str,
}

pub enum Popup {
    /// F1. `scroll`: lines scrolled down, on a terminal shorter than the help.
    Help {
        scroll: u16,
    },
    Info {
        title: String,
        rows: Vec<(String, String)>,
    },
    /// F3 View: read-only syntax-highlighted / Markdown / image / hex file viewer.
    FileView(Box<crate::viewer::FileView>),
    Source {
        selected: usize,
    },
    Settings(SettingsState),
    /// A measured recursive delete: the cost, and D to go ahead.
    Delete(crate::rmtree::Plan),
    /// F5/F6: "Copy X to: [target]", then Overwrite / Rename / Skip if the name is taken.
    Transfer(crate::transfer::Transfer),
    /// Alt+F8: earlier commands, newest last. Enter puts one in the command line.
    History {
        entries: Vec<String>,
        selected: usize,
    },
    /// F5 inside the Agent panel: live model list from `<llm_url>/models`.
    Models {
        models: Vec<String>,
        selected: usize,
    },
    /// Chunk 4 ephemeral approval gate for a `Gated` tool proposed by the Agent.
    /// Deliberately requires `A` to approve (never Enter reflex); `D`/`N`/`Esc` denies.
    Approve {
        side: usize,
        approval: Box<crate::tools::PendingApproval>,
    },
}

/// Where clickable things were drawn last frame. Written by `ui::draw`, read by mouse handling.
#[derive(Default)]
pub struct Hit {
    pub settings_button: Rect,
    /// sudo / systemd / docker badges; a click explains them.
    pub badges: Rect,
    /// The setting rows of the open Settings popup, one per line.
    pub settings_rows: Option<Rect>,
    /// A list popup's rows (F2 sources, Alt+F8 history) and the entry its first row shows.
    pub popup_list: Option<(Rect, usize)>,
    /// The × close button at the top right.
    pub close: Rect,
    /// How far F1 Help can scroll on this screen (0: it fits).
    pub help_max: u16,
    /// How far the Agent transcript can scroll up on this screen (prevents Home dead-zone).
    pub chat_max_scroll: usize,
    /// The table area of each panel (header row included), when on screen.
    pub lists: [Option<Rect>; 2],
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
    fn next(self) -> Self {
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
}

fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| "/".into())
}

/// Pure-Rust RFC 4648 base64 encoder (used for OSC 52 terminal clipboard copy).
pub fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Build an OSC 52 clipboard sequence (`\x1b]52;c;<base64>\x07`) understood by Windows Terminal,
/// Ghostty, WezTerm, Kitty, Alacritty, iTerm2, and SSH sessions.
pub fn osc52_sequence(text: &str) -> String {
    // Cap at 64 KiB so a huge reply never exceeds terminal OSC buffer limits.
    let bytes = text.as_bytes();
    let slice = if bytes.len() > 65_536 {
        let mut end = 65_536;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        &bytes[..end]
    } else {
        bytes
    };
    format!("\x1b]52;c;{}\x07", encode_base64(slice))
}

/// Sanitize pasted text for single-line inputs (command line, Agent prompt, Transfer, Settings).
/// Collapses CR/LF/Tab into single spaces, drops control chars, and caps length to 16 KiB.
pub fn sanitize_paste(raw: &str) -> String {
    const MAX_PASTE_BYTES: usize = 16 * 1024;
    let trimmed = raw.trim_end_matches(['\r', '\n']);
    let mut out = String::with_capacity(trimmed.len().min(MAX_PASTE_BYTES));
    let mut prev_space = false;
    for ch in trimmed.chars() {
        let mapped = if matches!(ch, '\r' | '\n' | '\t') {
            if prev_space {
                continue;
            }
            prev_space = true;
            ' '
        } else if ch.is_control() {
            continue;
        } else {
            prev_space = false;
            ch
        };
        if out.len() + mapped.len_utf8() > MAX_PASTE_BYTES {
            break;
        }
        out.push(mapped);
    }
    out
}

/// Best-effort read of the host system clipboard (Wayland, X11, or WSL Windows clipboard).
pub fn read_system_clipboard() -> Option<String> {
    if cfg!(test) {
        return None;
    }
    use std::process::Command;
    let timeout = Duration::from_millis(1500);
    let mut candidates: Vec<(&str, &[&str])> = Vec::new();
    if std::env::var_os("WAYLAND_DISPLAY").is_some() && crate::caps::in_path("wl-paste") {
        candidates.push(("wl-paste", &["--no-newline"]));
    }
    if std::env::var_os("DISPLAY").is_some() {
        if crate::caps::in_path("xclip") {
            candidates.push(("xclip", &["-o", "-selection", "clipboard"]));
        }
        if crate::caps::in_path("xsel") {
            candidates.push(("xsel", &["--clipboard", "--output"]));
        }
    }
    if crate::net::is_wsl() && crate::caps::in_path("powershell.exe") {
        candidates.push((
            "powershell.exe",
            &["-NoProfile", "-NonInteractive", "-Command", "Get-Clipboard"],
        ));
    }
    for (bin, args) in candidates {
        if let Ok(out) = crate::caps::output_within(Command::new(bin).args(args), timeout)
            && out.status.success()
        {
            let text = String::from_utf8_lossy(&out.stdout).into_owned();
            if !text.is_empty() {
                return Some(text);
            }
        }
    }
    None
}

/// Best-effort write to the host system clipboard (runs in a background thread alongside OSC 52).
pub fn write_system_clipboard(text: String) {
    if cfg!(test) || text.is_empty() {
        return;
    }
    std::thread::spawn(move || {
        use std::io::Write;
        use std::process::{Command, Stdio};
        let target: Option<(&str, &[&str])> =
            if std::env::var_os("WAYLAND_DISPLAY").is_some() && crate::caps::in_path("wl-copy") {
                Some(("wl-copy", &[]))
            } else if std::env::var_os("DISPLAY").is_some() && crate::caps::in_path("xclip") {
                Some(("xclip", &["-selection", "clipboard"]))
            } else if std::env::var_os("DISPLAY").is_some() && crate::caps::in_path("xsel") {
                Some(("xsel", &["--clipboard", "--input"]))
            } else if crate::net::is_wsl() && crate::caps::in_path("clip.exe") {
                Some(("clip.exe", &[]))
            } else {
                None
            };
        let Some((bin, args)) = target else {
            return;
        };
        if let Ok(mut child) = Command::new(bin)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(text.as_bytes());
            }
            let _ = child.wait();
        }
    });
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
            theme: Theme::ubuntu_for(term_caps),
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
            started: Instant::now(),
            backspace_guard: None,
            last_click: None,
            after_open: None,
            quit_armed: false,
            host: crate::ticker::hostname(),
            saved_agent: None,
        };
        app.apply_config();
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
        self.probe.set_llm_url(&self.config.llm_url);
        for p in &mut self.panels {
            if p.provider.configure(&self.config) {
                let _ = p.refresh();
            }
        }
        if let Some(saved) = &mut self.saved_agent {
            let _ = saved.configure(&self.config);
        }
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
            Source::Files => {
                let path = p.provider.current_dir()?.join(&item.name);
                path.is_file().then_some(path)
            }
            Source::Find => {
                let path = PathBuf::from(&item.key);
                path.is_file().then_some(path)
            }
            _ => p.provider.viewable_path(p.cursor),
        }
    }

    /// Replace the command line text and place the cursor at the end.
    pub(crate) fn set_cmdline(&mut self, text: String) {
        self.cmdline_cursor = text.chars().count();
        self.cmdline = text;
    }

    /// Clear the command line and reset the cursor to 0.
    pub(crate) fn clear_cmdline(&mut self) {
        self.cmdline.clear();
        self.cmdline_cursor = 0;
    }

    fn cmdline_byte_pos(&self) -> usize {
        let len = self.cmdline.chars().count();
        let idx = self.cmdline_cursor.min(len);
        self.cmdline
            .char_indices()
            .nth(idx)
            .map_or(self.cmdline.len(), |(b, _)| b)
    }

    fn cmdline_insert_char(&mut self, c: char) {
        let byte = self.cmdline_byte_pos();
        self.cmdline.insert(byte, c);
        self.cmdline_cursor = self.cmdline_cursor.min(self.cmdline.chars().count()) + 1;
    }

    fn cmdline_insert_str(&mut self, s: &str) {
        if s.is_empty() {
            return;
        }
        let byte = self.cmdline_byte_pos();
        self.cmdline.insert_str(byte, s);
        self.cmdline_cursor = self
            .cmdline_cursor
            .saturating_add(s.chars().count())
            .min(self.cmdline.chars().count());
    }

    fn cmdline_backspace(&mut self) {
        let len = self.cmdline.chars().count();
        let cur = self.cmdline_cursor.min(len);
        if cur == 0 {
            return;
        }
        let prev_byte = self
            .cmdline
            .char_indices()
            .nth(cur - 1)
            .map_or(0, |(b, _)| b);
        self.cmdline.remove(prev_byte);
        self.cmdline_cursor = cur - 1;
    }

    fn cmdline_delete(&mut self) {
        let len = self.cmdline.chars().count();
        let cur = self.cmdline_cursor.min(len);
        if cur >= len {
            return;
        }
        let byte = self.cmdline_byte_pos();
        self.cmdline.remove(byte);
        self.cmdline_cursor = cur;
    }

    fn cmdline_move_left(&mut self) {
        let len = self.cmdline.chars().count();
        self.cmdline_cursor = self.cmdline_cursor.min(len).saturating_sub(1);
    }

    fn cmdline_move_right(&mut self) {
        let len = self.cmdline.chars().count();
        self.cmdline_cursor = (self.cmdline_cursor.min(len) + 1).min(len);
    }

    fn cmdline_move_word_left(&mut self) {
        let chars: Vec<char> = self.cmdline.chars().collect();
        let mut i = self.cmdline_cursor.min(chars.len());
        while i > 0 && chars[i - 1].is_whitespace() {
            i -= 1;
        }
        while i > 0 && !chars[i - 1].is_whitespace() {
            i -= 1;
        }
        self.cmdline_cursor = i;
    }

    fn cmdline_move_word_right(&mut self) {
        let chars: Vec<char> = self.cmdline.chars().collect();
        let mut i = self.cmdline_cursor.min(chars.len());
        while i < chars.len() && !chars[i].is_whitespace() {
            i += 1;
        }
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        self.cmdline_cursor = i;
    }

    fn cmdline_delete_prev_word(&mut self) {
        let chars: Vec<char> = self.cmdline.chars().collect();
        let end = self.cmdline_cursor.min(chars.len());
        if end == 0 {
            return;
        }
        let mut start = end;
        while start > 0 && chars[start - 1].is_whitespace() {
            start -= 1;
        }
        while start > 0 && !chars[start - 1].is_whitespace() {
            start -= 1;
        }
        let start_b = self.cmdline.char_indices().nth(start).map_or(0, |(b, _)| b);
        let end_b = self
            .cmdline
            .char_indices()
            .nth(end)
            .map_or(self.cmdline.len(), |(b, _)| b);
        self.cmdline.replace_range(start_b..end_b, "");
        self.cmdline_cursor = start;
    }

    pub(crate) fn copy_to_clipboard(&mut self, text: String, label: &str) {
        self.last_yanked = Some(text.clone());
        self.pending_clipboard = Some(text);
        self.verdict(format!("Copied {label} to clipboard"), false);
    }

    /// Paste text (from terminal bracketed paste or Ctrl+V) into whichever input field is active.
    pub fn handle_paste(&mut self, raw: &str) {
        let clean = sanitize_paste(raw);
        if clean.is_empty() {
            return;
        }
        self.message = None;
        self.armed = None;
        if let Some(Popup::Transfer(t)) = &mut self.popup {
            if t.conflicts.is_empty() {
                t.target.push_str(&clean);
                t.error = None;
            }
            return;
        }
        if let Some(Popup::Settings(st)) = &mut self.popup {
            if let Some(buf) = &mut st.editing {
                buf.push_str(&clean);
            }
            return;
        }
        if self.popup.is_some() {
            return;
        }
        if self.panels[self.active].searching {
            self.panels[self.active].filter.push_str(&clean);
            return;
        }
        self.history.stop_browsing();
        self.panels[self.active].provider.chat_prompt_reset();
        self.cmdline_insert_str(&clean);
    }

    /// Read from the host system clipboard (or in-app last yanked text) and paste at cursor.
    pub(crate) fn paste_from_clipboard(&mut self) {
        if let Some(text) = read_system_clipboard().or_else(|| self.last_yanked.clone()) {
            self.handle_paste(&text);
        } else {
            self.info("Clipboard is empty (or paste with terminal Ctrl+Shift+V)");
        }
    }

    pub fn any_streaming(&self) -> bool {
        self.panels.iter().any(|p| p.provider.streaming())
            || self.saved_agent.as_ref().is_some_and(|p| p.streaming())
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
    fn request_quit(&mut self, confirmed: bool) {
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

    pub fn handle_mouse(&mut self, m: MouseEvent) {
        // Ignore mouse moves/releases before touching armed/quit state so button-up never
        // disarms a pending × / Ctrl+Q confirmation.
        if !matches!(
            m.kind,
            MouseEventKind::Down(MouseButton::Left | MouseButton::Right)
                | MouseEventKind::ScrollUp
                | MouseEventKind::ScrollDown
        ) {
            return;
        }
        let quit_armed = std::mem::take(&mut self.quit_armed);
        if m.kind == MouseEventKind::Down(MouseButton::Left)
            && self.hit.close.contains(Position::new(m.column, m.row))
        {
            self.request_quit(quit_armed);
            return;
        }
        // Any substantive click/scroll clears transient command-line notices.
        self.message = None;
        // Right click is Esc, whatever Esc means at that moment: close a popup or the copy
        // dialog, cancel a prompt, clear the filter or the marks. Sent as a real Esc key, so
        // it can never drift from what the key does.
        if m.kind == MouseEventKind::Down(MouseButton::Right) {
            self.last_click = None;
            self.handle_key(KeyEvent::from(KeyCode::Esc));
            return;
        }
        if matches!(
            m.kind,
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
        ) {
            let up = m.kind == MouseEventKind::ScrollUp;
            let agent_active = self.is_agent_active();
            let max_chat = self.hit.chat_max_scroll;
            match &mut self.popup {
                Some(Popup::FileView(fv)) => {
                    fv.scroll = if up {
                        fv.scroll.saturating_sub(3)
                    } else {
                        fv.scroll.saturating_add(3).min(self.hit.help_max)
                    };
                }
                Some(Popup::Help { scroll }) => {
                    *scroll = if up {
                        scroll.saturating_sub(3)
                    } else {
                        scroll.saturating_add(3).min(self.hit.help_max)
                    };
                }
                None if agent_active => {
                    let p = &mut self.panels[self.active].provider;
                    p.chat_clamp_scroll(max_chat);
                    p.chat_scroll(if up { -3 } else { 3 });
                    p.chat_clamp_scroll(max_chat);
                }
                _ => {}
            }
            return;
        }
        let at = Position::new(m.column, m.row);
        // Allow clicking ≡ Settings to toggle Settings closed, but never let top-bar clicks
        // silently replace modal dialogs like Approve, Delete, or Transfer.
        if self.hit.settings_button.contains(at)
            && matches!(self.popup, None | Some(Popup::Settings(_)))
        {
            self.armed = None;
            if matches!(self.popup, Some(Popup::Settings(_))) {
                self.popup = None;
            } else {
                self.open_settings();
            }
            return;
        }
        // A list popup (F2 sources, Alt+F8 history, F5 models): click picks, double click is Enter.
        if let Some((rows, first)) = self.hit.popup_list
            && rows.contains(at)
            && matches!(
                self.popup,
                Some(Popup::Source { .. } | Popup::History { .. } | Popup::Models { .. })
            )
        {
            let i = first + (m.row - rows.y) as usize;
            let double = self
                .last_click
                .is_some_and(|(t, s, j)| s == POPUP_SIDE && j == i && t.elapsed() < DOUBLE_CLICK);
            match &mut self.popup {
                Some(Popup::Source { selected }) => *selected = i.min(Source::ALL.len() - 1),
                Some(Popup::History { selected, entries }) => {
                    *selected = i.min(entries.len().saturating_sub(1))
                }
                Some(Popup::Models { selected, models }) => {
                    *selected = i.min(models.len().saturating_sub(1))
                }
                _ => {}
            }
            if double {
                self.last_click = None;
                self.handle_key(KeyEvent::from(KeyCode::Enter));
            } else {
                self.last_click = Some((Instant::now(), POPUP_SIDE, i));
            }
            return;
        }
        // Inside Settings: a click selects a setting, a double click changes it (as Enter).
        if let Some(rows) = self.hit.settings_rows
            && rows.contains(at)
            && matches!(self.popup, Some(Popup::Settings(_)))
        {
            if matches!(&self.popup, Some(Popup::Settings(st)) if st.editing.is_some()) {
                return; // typing an editor command: clicks must not save it half-typed
            }
            let i = (m.row - rows.y) as usize;
            let double = self.last_click.is_some_and(|(t, s, j)| {
                s == SETTINGS_SIDE && j == i && t.elapsed() < DOUBLE_CLICK
            });
            if let Some(Popup::Settings(st)) = &mut self.popup {
                st.selected = i;
            }
            if double {
                self.last_click = None;
                self.handle_key(KeyEvent::from(KeyCode::Enter));
            } else {
                self.last_click = Some((Instant::now(), SETTINGS_SIDE, i));
            }
            return;
        }
        if self.popup.is_some() {
            return;
        }
        if self.hit.badges.contains(at) {
            self.armed = None;
            self.show_system();
            return;
        }
        if self.hit.keybar.contains(at) && self.hit.key_cell > 0 {
            let k = ((m.column - self.hit.keybar.x) / self.hit.key_cell) as u8 + 1;
            if (1..=10).contains(&k) {
                self.handle_key(KeyEvent::from(KeyCode::F(k)));
            }
            return;
        }
        // Any click outside the keybar disarms a pending two-press confirmation.
        self.armed = None;
        for side in 0..2 {
            let Some(list) = self.hit.lists[side] else {
                continue;
            };
            if !list.contains(at) {
                continue;
            }
            if self.active != side {
                self.panels[self.active].searching = false;
                self.cancel_prompt();
                self.active = side;
            }
            if self.panels[side].provider.source() == Source::Agent {
                self.last_click = None;
                return;
            }
            // Row 0 of the table area is the header.
            let mut clicked = None;
            if let Some(row) = (m.row - list.y).checked_sub(1) {
                let p = &mut self.panels[side];
                let shown = p.visible();
                if let Some(&idx) = shown.get(p.state.offset() + row as usize)
                    && p.provider.items()[idx].kind != crate::provider::ItemKind::Header
                {
                    if p.cursor != idx {
                        self.armed = None;
                    }
                    p.cursor = idx;
                    clicked = Some(idx);
                }
            }
            // Terminals report clicks, not double clicks: two on the same row in quick
            // succession are one, and act as Enter on it.
            let Some(idx) = clicked else {
                self.last_click = None;
                return;
            };
            let double = self
                .last_click
                .is_some_and(|(t, s, i)| s == side && i == idx && t.elapsed() < DOUBLE_CLICK);
            if double {
                self.last_click = None;
                self.activate_cursor();
            } else {
                self.last_click = Some((Instant::now(), side, idx));
            }
            return;
        }
    }

    /// Enter on the cursor row (also a double click): open, run, go up on `..`.
    fn activate_cursor(&mut self) {
        if !self.panels[self.active].has_selection() {
            self.error(anyhow::anyhow!("No row matches the filter (Esc clears it)"));
            return;
        }
        let idx = self.panels[self.active].cursor;
        let r = self.panels[self.active].provider.activate(idx);
        self.apply_nav(r);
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

    fn error(&mut self, e: anyhow::Error) {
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

    pub fn handle_key(&mut self, key: KeyEvent) {
        self.message = None;
        if key.code != KeyCode::Backspace {
            self.backspace_guard = None;
        }
        // Any key disarms. The one key that confirms is checked against what was armed.
        let armed = self.armed.take();

        let quit_armed = std::mem::take(&mut self.quit_armed);
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && key.code == KeyCode::Char('q') {
            self.request_quit(quit_armed);
            return;
        }
        if matches!(self.popup, Some(Popup::Settings(_))) {
            self.settings_key(key);
            return;
        }
        if matches!(self.popup, Some(Popup::Transfer(_))) {
            self.transfer_key(key);
            return;
        }
        if self.popup.is_some() {
            self.popup_key(key);
            return;
        }
        if self.panels[self.active].searching && self.search_key(key) {
            return;
        }

        match key.code {
            KeyCode::F(10) => {
                if self.is_agent_active() {
                    self.info("In Agent, use ↑↓ / PgUp / PgDn to scroll the chat");
                    return;
                }
                if self.prompt.is_some() {
                    self.cancel_prompt();
                }
                self.panels[self.active].searching = true;
            }
            KeyCode::F(1) => self.popup = Some(Popup::Help { scroll: 0 }),
            KeyCode::F(2) => {
                let cur = self.panels[self.active].provider.source();
                let selected = Source::ALL.iter().position(|s| *s == cur).unwrap_or(0);
                // Fresh answers for the greyed-out list (Docker may have started since).
                self.probe.refresh();
                self.popup = Some(Popup::Source { selected });
            }
            KeyCode::F(3) => self.show_info(),
            KeyCode::F(9) => self.layout = self.layout.next(),
            KeyCode::F(5)
                if self.is_agent_active() && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                if let Err(why) = self.key_available(self.active, 5) {
                    self.message_error(why);
                } else {
                    self.open_models_picker();
                }
            }
            KeyCode::F(6)
                if self.is_agent_active()
                    && !key.modifiers.contains(KeyModifiers::ALT)
                    && self.panels[self.active]
                        .provider
                        .pending_approval()
                        .is_some() =>
            {
                self.open_agent_gate(self.active);
            }
            KeyCode::F(n) if (4..=8).contains(&n) && !key.modifiers.contains(KeyModifiers::ALT) => {
                self.fkey(n, armed)
            }
            KeyCode::Char('r') if ctrl => self.refresh_all(),
            // Ctrl+Shift+C (when not intercepted by terminal): copy input line or last Agent reply.
            KeyCode::Char('C') if ctrl && key.modifiers.contains(KeyModifiers::SHIFT) => {
                if !self.cmdline.is_empty() {
                    let text = self.cmdline.clone();
                    self.copy_to_clipboard(text, "input line");
                } else if self.is_agent_active() {
                    if let Some((label, text)) =
                        self.panels[self.active].provider.chat_last_copyable()
                    {
                        self.copy_to_clipboard(text, &label);
                    } else {
                        self.info("Nothing to copy yet in Agent");
                    }
                } else {
                    self.info("Nothing in the input line to copy");
                }
            }
            // Ctrl+C never quits: stops an Agent stream/bench, cancels the newest job, or clears input.
            KeyCode::Char('c') if ctrl => {
                if self.panels[self.active].provider.chat_stop()
                    || self.panels[self.other()].provider.chat_stop()
                    || self.saved_agent.as_mut().is_some_and(|p| p.chat_stop())
                {
                    self.info("Stopped Agent reply / benchmark");
                } else if let Some(label) = self.jobs.cancel_newest() {
                    let label = label.to_string();
                    self.info(format!("Cancelling {label}…"));
                } else {
                    self.cancel_prompt();
                }
            }
            KeyCode::Char('t') if ctrl => {
                self.change_setting(crate::settings::Setting::Skin, 1);
                if self.message.is_none() {
                    self.info(format!("Skin: {}", self.theme.name));
                }
            }
            KeyCode::Char('s') if ctrl => self.open_settings(),
            KeyCode::Char('a') if ctrl => self.ask_rusty(),
            KeyCode::Char('k') if ctrl && self.is_agent_active() => {
                if let Some(msg) = self.panels[self.active].provider.chat_compact() {
                    self.info(msg);
                }
            }
            KeyCode::Char('y' | 'Y') if ctrl => {
                if !self.cmdline.is_empty() {
                    let text = self.cmdline.clone();
                    self.copy_to_clipboard(text, "input line");
                } else if self.is_agent_active() {
                    if let Some((label, text)) =
                        self.panels[self.active].provider.chat_last_copyable()
                    {
                        self.copy_to_clipboard(text, &label);
                    } else {
                        self.info("Nothing to copy yet in Agent");
                    }
                } else {
                    self.info("Nothing in the input line to copy");
                }
            }
            KeyCode::Char('v' | 'V') if ctrl => self.paste_from_clipboard(),
            KeyCode::Char('u' | 'U') if ctrl => {
                self.clear_cmdline();
            }
            KeyCode::Char('w' | 'W') if ctrl => {
                self.cmdline_delete_prev_word();
            }
            // NC's Ctrl+O: the panels step aside for your own shell.
            KeyCode::Char('o') if ctrl => {
                let cwd = self.panels[self.active]
                    .provider
                    .current_dir()
                    .map_or_else(home, Path::to_path_buf);
                self.pending_terminal = Some(TerminalRun::own_shell(cwd));
            }
            // History: NC's Ctrl+E back, Ctrl+X forward (walks Agent prompts when in Agent); Alt+F8 the whole list.
            KeyCode::Char('e') if ctrl && self.prompt.is_none() => {
                if self.is_agent_active() {
                    if let Some(c) = self.panels[self.active]
                        .provider
                        .chat_prompt_back(&self.cmdline)
                    {
                        self.set_cmdline(c);
                    }
                } else if let Some(c) = self.history.back(&self.cmdline) {
                    self.set_cmdline(c);
                }
            }
            KeyCode::Char('x') if ctrl && self.prompt.is_none() => {
                if self.is_agent_active() {
                    if let Some(c) = self.panels[self.active].provider.chat_prompt_forward() {
                        self.set_cmdline(c);
                    }
                } else if let Some(c) = self.history.forward() {
                    self.set_cmdline(c);
                }
            }
            KeyCode::F(8) if key.modifiers.contains(KeyModifiers::ALT) => {
                let entries = self.history.entries.clone();
                if entries.is_empty() {
                    self.info("No commands yet; anything run from the command line lands here");
                } else {
                    self.popup = Some(Popup::History {
                        selected: entries.len() - 1,
                        entries,
                    });
                }
            }
            KeyCode::Char('f') if ctrl => self.ask_find(),
            KeyCode::Tab => {
                self.cancel_prompt();
                self.active = self.other();
            }
            // Marking, NC style: Insert marks and moves on; Shift+arrows mark as they go.
            KeyCode::Insert => {
                let p = &mut self.panels[self.active];
                p.toggle_mark(p.cursor);
                self.move_cursor(1);
            }
            KeyCode::Down | KeyCode::Up if key.modifiers.contains(KeyModifiers::SHIFT) => {
                let p = &mut self.panels[self.active];
                p.toggle_mark(p.cursor);
                self.move_cursor(if key.code == KeyCode::Down { 1 } else { -1 });
            }
            // `+` `-` `*` mark by pattern only on an empty command line in table panels:
            // inside Agent or a command they are ordinary characters.
            KeyCode::Char(c @ ('+' | '-'))
                if !ctrl
                    && !self.is_agent_active()
                    && self.cmdline.is_empty()
                    && self.prompt.is_none() =>
            {
                self.prompt = Some(PendingPrompt {
                    side: self.active,
                    item: None,
                    key: if c == '+' { MARK_PROMPT } else { UNMARK_PROMPT },
                    label: if c == '+' {
                        "Mark (*.txt, or part of a name): "
                    } else {
                        "Unmark (*.txt, or part of a name): "
                    },
                });
            }
            KeyCode::Char('*')
                if !ctrl
                    && !self.is_agent_active()
                    && self.cmdline.is_empty()
                    && self.prompt.is_none() =>
            {
                self.panels[self.active].invert_marks();
                let n = self.panels[self.active].marks.len();
                self.info(format!("{n} marked"));
            }
            KeyCode::Up => self.move_cursor(-1),
            KeyCode::Down => self.move_cursor(1),
            KeyCode::PageUp => self.move_cursor(-20),
            KeyCode::PageDown => self.move_cursor(20),
            KeyCode::Left if ctrl => self.cmdline_move_word_left(),
            KeyCode::Right if ctrl => self.cmdline_move_word_right(),
            KeyCode::Left => self.cmdline_move_left(),
            KeyCode::Right => self.cmdline_move_right(),
            KeyCode::Delete => self.cmdline_delete(),
            KeyCode::Home => {
                if !self.cmdline.is_empty() || self.prompt.is_some() {
                    self.cmdline_cursor = 0;
                } else {
                    self.move_cursor(isize::MIN / 2);
                }
            }
            KeyCode::End => {
                if !self.cmdline.is_empty() || self.prompt.is_some() {
                    self.cmdline_cursor = self.cmdline.chars().count();
                } else {
                    self.move_cursor(isize::MAX / 2);
                }
            }
            KeyCode::Esc => {
                let p = &mut self.panels[self.active];
                let idle = self.prompt.is_none() && self.cmdline.is_empty();
                if idle && !p.filter.is_empty() {
                    p.clear_filter();
                } else if idle && !p.marks.is_empty() {
                    let n = p.marks.len();
                    p.marks.clear();
                    self.info(format!("Cleared {n} marks"));
                } else if idle
                    && let Some(summary) = p
                        .provider
                        .pending_approval()
                        .map(|a| crate::provider::sanitize(&a.summary))
                {
                    p.provider.resolve_approval(false, false);
                    self.verdict(format!("Denied: {summary}"), false);
                } else {
                    self.cancel_prompt();
                }
            }
            KeyCode::Enter => self.enter(),
            KeyCode::Backspace => {
                // Deleting text and going up a folder share a key. A held Backspace must stop
                // at an empty line, not carry on up the tree. Terminals do not report key
                // release, only repeats (~30 ms apart), so "still the same press" is timing.
                let same_press = self
                    .backspace_guard
                    .take()
                    .is_some_and(|t| t.elapsed() < BACKSPACE_HOLD);
                if !self.cmdline.is_empty() || self.prompt.is_some() {
                    self.cmdline_backspace();
                    self.backspace_guard = Some(Instant::now());
                } else if self.is_agent_active() {
                    // Nothing to delete in the chat prompt; do not navigate away.
                } else if same_press {
                    self.backspace_guard = Some(Instant::now());
                    self.info("Command line is empty. Backspace again to go up a folder.");
                } else {
                    let r = self.panels[self.active].provider.back();
                    self.apply_nav(r);
                }
            }
            KeyCode::Char(c) if !ctrl => {
                self.history.stop_browsing();
                self.panels[self.active].provider.chat_prompt_reset();
                self.cmdline_insert_char(c);
            }
            _ => {}
        }
    }

    /// Typing into the F10 filter. Returns false for keys that should also do their usual
    /// thing (arrows move through the matches; F-keys and Tab leave the box, filter kept).
    fn search_key(&mut self, key: KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let p = &mut self.panels[self.active];
        match key.code {
            KeyCode::Char('v' | 'V') if ctrl => {
                self.paste_from_clipboard();
                return true;
            }
            KeyCode::Char(c) if !ctrl => p.filter.push(c),
            KeyCode::Backspace => {
                p.filter.pop();
            }
            KeyCode::Esc => p.clear_filter(),
            KeyCode::Enter | KeyCode::F(10) => p.searching = false,
            KeyCode::Up
            | KeyCode::Down
            | KeyCode::PageUp
            | KeyCode::PageDown
            | KeyCode::Home
            | KeyCode::End => return false,
            _ => {
                p.searching = false;
                return false;
            }
        }
        p.jump_to_match();
        true
    }

    /// What the top-bar badges mean, in words.
    pub fn show_system(&mut self) {
        let caps = self.probe.get();
        let rows = caps
            .list()
            .iter()
            .map(|(name, cap)| {
                let mark = match cap {
                    Cap::Ok(_) => "✓",
                    Cap::Warn(_) => "!",
                    Cap::Missing(_) => "✗",
                    Cap::Unknown => "…",
                };
                (format!("{mark} {name}"), cap.why().to_string())
            })
            .collect();
        self.popup = Some(Popup::Info {
            title: "This system".into(),
            rows,
        });
    }

    fn ask_find(&mut self) {
        if self.panels[self.active].provider.current_dir().is_none() {
            self.error(anyhow::anyhow!(
                "Find searches a folder: open Files here first (F2)"
            ));
            return;
        }
        self.clear_cmdline();
        self.prompt = Some(PendingPrompt {
            side: self.active,
            item: None,
            key: FIND_PROMPT,
            label: "Find (part of a name, or *.rs): ",
        });
    }

    /// One-key sibling handoff (`Ctrl+A`): open/focus Rusty in the opposite panel and
    /// pre-fill the chat line with the selected item's context.
    fn ask_rusty(&mut self) {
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
    fn start_find(&mut self, side: usize, pattern: &str) {
        let Some(root) = self.panels[side]
            .provider
            .current_dir()
            .map(Path::to_path_buf)
        else {
            return;
        };
        match FindProvider::start(root.clone(), pattern.to_string()) {
            Ok((mut provider, job)) => {
                provider.configure(&self.config);
                let panel = &mut self.panels[side];
                panel.last_dir = root;
                panel.provider = Box::new(provider);
                panel.cursor = 0;
                panel.state = TableState::default();
                panel.new_listing();
                self.jobs.spawn(side, job);
            }
            Err(e) => self.error(e),
        }
    }

    /// Put Files in this panel at `dir`, cursor on `select`.
    fn open_files(&mut self, side: usize, dir: PathBuf, select: Option<String>) -> Result<()> {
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
    fn open_share(&mut self, share: crate::net::Share) {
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

    fn cancel_prompt(&mut self) {
        self.history.stop_browsing();
        self.panels[self.active].provider.chat_prompt_reset();
        self.prompt = None;
        self.clear_cmdline();
    }

    fn move_cursor(&mut self, delta: isize) {
        let max_chat = self.hit.chat_max_scroll;
        let p = &mut self.panels[self.active];
        if p.provider.source() == Source::Agent {
            p.provider.chat_clamp_scroll(max_chat);
            p.provider.chat_scroll(delta);
            p.provider.chat_clamp_scroll(max_chat);
            return;
        }
        let shown = p.selectable();
        if shown.is_empty() {
            return;
        }
        let at = shown.iter().position(|&i| i == p.cursor).unwrap_or(0) as isize;
        p.cursor = shown[(at + delta).clamp(0, shown.len() as isize - 1) as usize];
    }

    /// F-keys with marks: one action on every marked item (key_available checked `multi`).
    fn fkey_marked(&mut self, side: usize, key: u8, marked: Vec<usize>, armed: Option<Armed>) {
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

    fn fkey(&mut self, key: u8, armed: Option<Armed>) {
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

        // Copy and move: the dialog shows where, and asks before replacing anything.
        if def.needs_target_dir {
            self.start_transfer(side, &[idx], key, def.label);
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
        if let Some(label) = def.prompt {
            self.clear_cmdline();
            self.prompt = Some(PendingPrompt {
                side,
                item,
                key,
                label,
            });
            return;
        }
        self.perform(side, idx, key, None);
    }

    /// F3, owned by the shell: syntax-highlighted file viewer on regular files,
    /// otherwise the provider's cheap details plus the expensive extras.
    fn show_info(&mut self) {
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

    fn open_models_picker(&mut self) {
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

    fn workspace_ctx(&self) -> crate::tools::WorkspaceCtx {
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
            caps: self.probe.get(),
            llm,
        }
    }

    fn perform(&mut self, side: usize, idx: usize, key: u8, input: Option<&str>) {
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

    fn apply_outcome(&mut self, side: usize, o: Outcome) {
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
        for side in 0..2 {
            self.panels[side].provider.poll();
            if let Some((text, error)) = self.panels[side].provider.take_bench_verdict() {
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
                // A background refresh that fails stays quiet: the next one may work, and an
                // error popping up while you type is worse than a stale row for two seconds.
                let _ = p.refresh();
            }
        }
        if let Some(saved) = &mut self.saved_agent {
            saved.poll();
            if let Some((text, error)) = saved.take_bench_verdict() {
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
        if let Some(Popup::Approve { side, approval }) = &self.popup
            && approval.is_expired()
        {
            let side = *side;
            let name = crate::provider::sanitize(&approval.tool_name);
            self.popup = None;
            self.panels[side].provider.resolve_approval(false, true);
            self.message_error(format!("Approval expired for `{name}` (TTL elapsed)"));
        }
    }

    fn open_agent_gate(&mut self, side: usize) {
        if let Some(approval) = self.panels[side].provider.open_pending_approval() {
            self.popup = Some(Popup::Approve {
                side,
                approval: Box::new(approval),
            });
        }
    }

    /// The row the armed verb points at, if it is still in this panel.
    pub fn armed_row(&self, side: usize) -> Option<usize> {
        let a = self.armed.as_ref().filter(|a| a.side == side)?;
        self.panels[side].index_of(&a.item)
    }

    fn apply_nav(&mut self, r: Result<Nav>) {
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

    fn enter(&mut self) {
        if let Some(p) = self.prompt.take() {
            let input = std::mem::take(&mut self.cmdline);
            self.cmdline_cursor = 0;
            if p.key == FIND_PROMPT {
                self.start_find(p.side, &input);
                return;
            }
            if p.key == MARK_PROMPT || p.key == UNMARK_PROMPT {
                let on = p.key == MARK_PROMPT;
                let n = self.panels[p.side].mark_matching(input.trim(), on);
                let total = self.panels[p.side].marks.len();
                self.info(format!(
                    "{} {n}; {total} marked",
                    if on { "Marked" } else { "Unmarked" }
                ));
                return;
            }
            let panel = &self.panels[p.side];
            let idx = p
                .item
                .and_then(|k| panel.index_of(&k))
                .unwrap_or(panel.cursor);
            self.perform(p.side, idx, p.key, Some(&input));
            return;
        }
        let cmd = self.cmdline.trim().to_string();
        if self.is_agent_active() {
            if cmd.is_empty() {
                if self.panels[self.active]
                    .provider
                    .pending_approval()
                    .is_some()
                {
                    self.open_agent_gate(self.active);
                }
                return;
            }
            self.clear_cmdline();
            let ctx = self.workspace_ctx();
            if let Err(e) = self.panels[self.active].provider.chat_submit(&cmd, ctx) {
                self.error(e);
            }
            return;
        }
        if !cmd.is_empty() {
            // The raw line: a leading space means "do not remember this one".
            self.history.push(&self.cmdline);
        }
        if cmd.is_empty() {
            self.activate_cursor();
            return;
        }
        self.clear_cmdline();
        // A network share: `\\server\share` or `smb://server/share`, with or without `cd`.
        let target = cmd.strip_prefix("cd ").map(str::trim).unwrap_or(&cmd);
        if let Some(share) = crate::net::parse(target) {
            self.open_share(share);
            return;
        }
        if cmd == "cd" || cmd.starts_with("cd ") {
            let arg = cmd[2..].trim();
            let path = if arg.is_empty() || arg == "~" {
                home()
            } else if let Some(rest) = arg.strip_prefix("~/") {
                home().join(rest)
            } else {
                PathBuf::from(arg)
            };
            let r = self.panels[self.active].provider.goto(&path);
            self.apply_nav(r);
            return;
        }
        if cmd == "bg" || cmd.starts_with("bg ") {
            let shell_cmd = cmd[2..].trim();
            if shell_cmd.is_empty() {
                self.message_error(
                    "Usage: bg <command> (runs as a durable background job)".into(),
                );
                return;
            }
            let cwd = self.panels[self.active]
                .provider
                .current_dir()
                .map(Path::to_path_buf)
                .unwrap_or_else(home);
            let label = format!("bg: {shell_cmd}");
            self.spawn_durable(
                label,
                DurableSpec::Shell {
                    cmd: shell_cmd.to_string(),
                    cwd,
                },
            );
            return;
        }
        let cwd = self.panels[self.active]
            .provider
            .current_dir()
            .map(Path::to_path_buf);
        self.pending_terminal = Some(TerminalRun::new(cmd, cwd.unwrap_or_else(home)));
    }

    fn popup_key(&mut self, key: KeyEvent) {
        // Ephemeral approval gate: ONLY `A` approves; Enter is deliberately not a yes.
        if let Some(Popup::Approve { side, approval }) = &self.popup {
            let side = *side;
            let expired = approval.is_expired();
            let summary = crate::provider::sanitize(&approval.summary);
            match key.code {
                KeyCode::Char('a' | 'A') => {
                    self.popup = None;
                    if expired {
                        self.panels[side].provider.resolve_approval(false, true);
                        self.message_error(format!("Approval expired: {summary}"));
                    } else {
                        self.panels[side].provider.resolve_approval(true, false);
                        if self.panels[side].provider.take_mutated() {
                            self.refresh_quiet();
                        }
                        self.verdict(format!("Approved: {summary}"), false);
                    }
                }
                KeyCode::Char('d' | 'D' | 'n' | 'N') | KeyCode::Esc | KeyCode::F(10) => {
                    self.popup = None;
                    self.panels[side].provider.resolve_approval(false, false);
                    self.verdict(format!("Denied: {summary}"), false);
                }
                KeyCode::Enter => {
                    self.info("Press A to approve or D/Esc to deny (Enter does not approve)");
                }
                _ => {}
            }
            return;
        }
        // The cost dialog: only D deletes. Enter is not a yes here: a reflex must not be one.
        if let Some(Popup::Delete(plan)) = &self.popup {
            match key.code {
                KeyCode::Char('d' | 'D') => {
                    let plan = plan.clone();
                    self.panels[plan.side].marks.clear();
                    if cfg!(test) {
                        self.jobs.spawn(plan.side, crate::rmtree::delete_spec(plan));
                    } else {
                        let label = format!("Delete {}", crate::provider::sanitize(&plan.what()));
                        self.spawn_durable(
                            label,
                            DurableSpec::Delete {
                                roots: plan.roots,
                                expected_items: plan.cost.items(),
                            },
                        );
                    }
                    self.popup = None;
                }
                KeyCode::Esc
                | KeyCode::Enter
                | KeyCode::Char('n' | 'N' | 'c' | 'C')
                | KeyCode::F(10) => {
                    let what = crate::provider::sanitize(&plan.what());
                    self.popup = None;
                    self.verdict(format!("Kept {what}"), false);
                }
                _ => {}
            }
            return;
        }
        if let Some(Popup::FileView(fv)) = &mut self.popup {
            match key.code {
                KeyCode::Up | KeyCode::Char('k') => fv.scroll = fv.scroll.saturating_sub(1),
                KeyCode::Down | KeyCode::Char('j') => {
                    fv.scroll = fv.scroll.saturating_add(1).min(self.hit.help_max)
                }
                KeyCode::PageUp => fv.scroll = fv.scroll.saturating_sub(16),
                KeyCode::PageDown | KeyCode::Char(' ') => {
                    fv.scroll = fv.scroll.saturating_add(16).min(self.hit.help_max)
                }
                KeyCode::Home => fv.scroll = 0,
                KeyCode::End => fv.scroll = self.hit.help_max,
                KeyCode::Char('w' | 'W') => {
                    fv.wrap = !fv.wrap;
                    fv.scroll = 0;
                }
                KeyCode::Char('m' | 'M') if fv.is_markdown() => {
                    fv.render_markdown = !fv.render_markdown;
                    fv.scroll = 0;
                }
                KeyCode::F(4) => {
                    self.popup = None;
                    self.fkey(4, None);
                }
                KeyCode::Esc
                | KeyCode::Enter
                | KeyCode::F(3)
                | KeyCode::F(10)
                | KeyCode::Char('q' | 'Q') => self.popup = None,
                _ => {}
            }
            return;
        }
        match (&mut self.popup, key.code) {
            // Help scrolls on a short terminal (the drawing clamps to what is there).
            (Some(Popup::Help { scroll }), KeyCode::Up) => *scroll = scroll.saturating_sub(1),
            (Some(Popup::Help { scroll }), KeyCode::Down) => {
                *scroll = scroll.saturating_add(1).min(self.hit.help_max)
            }
            (Some(Popup::Help { scroll }), KeyCode::PageUp) => *scroll = scroll.saturating_sub(10),
            (Some(Popup::Help { scroll }), KeyCode::PageDown) => {
                *scroll = scroll.saturating_add(10).min(self.hit.help_max)
            }
            (Some(Popup::History { selected, .. }), KeyCode::Up) => {
                *selected = selected.saturating_sub(1)
            }
            (Some(Popup::History { selected, entries }), KeyCode::Down) => {
                *selected = (*selected + 1).min(entries.len().saturating_sub(1))
            }
            (Some(Popup::History { selected, entries }), KeyCode::Enter) => {
                // Into the command line to look at or change, not run blind.
                let picked = entries.get(*selected).cloned().unwrap_or_default();
                self.set_cmdline(picked);
                self.popup = None;
            }
            (Some(Popup::Models { selected, .. }), KeyCode::Up) => {
                *selected = selected.saturating_sub(1)
            }
            (Some(Popup::Models { selected, models }), KeyCode::Down) => {
                *selected = (*selected + 1).min(models.len().saturating_sub(1))
            }
            (Some(Popup::Models { selected, models }), KeyCode::Enter) => {
                let picked = models.get(*selected).cloned();
                self.popup = None;
                if let Some(m) = picked {
                    self.set_typed_setting(crate::settings::Setting::LlmModel, m.clone());
                    self.verdict(format!("Model: {m}"), false);
                }
            }
            (Some(Popup::Source { selected }), KeyCode::Up) => {
                *selected = selected.saturating_sub(1)
            }
            (Some(Popup::Source { selected }), KeyCode::Down) => {
                *selected = (*selected + 1).min(Source::ALL.len() - 1)
            }
            (Some(Popup::Source { selected }), KeyCode::Enter) => {
                let src = Source::ALL[*selected];
                self.popup = None;
                if let Err(e) = self.switch_source(self.active, src) {
                    self.error(e);
                }
            }
            (
                _,
                KeyCode::Esc
                | KeyCode::Enter
                | KeyCode::F(1)
                | KeyCode::F(2)
                | KeyCode::F(3)
                | KeyCode::F(10),
            ) => self.popup = None,
            _ => {}
        }
    }

    /// The ticker is on screen and moving: the loop should redraw often.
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
        let panel = &mut self.panels[side];
        if panel.provider.source() == src {
            return Ok(());
        }
        if let Some(d) = panel.provider.current_dir() {
            panel.last_dir = d.to_path_buf();
        }
        let provider: Box<dyn Provider> = match src {
            Source::Files => Box::new(FilesProvider::new(panel.last_dir.clone())?),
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
            Source::Find => anyhow::bail!("Find opens with Ctrl+F in a Files panel"),
        };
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

    pub fn refresh_all(&mut self) {
        for i in 0..2 {
            if let Err(e) = self.panels[i].refresh() {
                self.error(e);
            }
        }
    }

    /// Refresh without replacing an error message that is already showing.
    fn refresh_quiet(&mut self) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::crossterm::event::{KeyEventKind, KeyEventState};
    use std::fs;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent {
            code,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        }
    }

    fn type_str(app: &mut App, s: &str) {
        for c in s.chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
    }

    fn select(app: &mut App, name: &str) {
        let p = &mut app.panels[app.active];
        p.cursor = p
            .provider
            .items()
            .iter()
            .position(|i| i.name == name)
            .expect(name);
    }

    /// Tests never read or write the real ~/.config.
    fn no_config() -> PathBuf {
        PathBuf::from("/nonexistent/rusty-commander-test/config.toml")
    }

    fn setup() -> (tempfile::TempDir, App) {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.txt"), "hello").unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        let app = App::new(dir.path().to_path_buf(), no_config()).unwrap();
        (dir, app)
    }

    // Exercise the real key paths and assert on the resulting filesystem state.

    #[test]
    fn search_filters_and_actions_hit_the_match_on_screen() {
        let (dir, mut app) = setup();
        for f in ["b.log", "c.log", "d.txt"] {
            fs::write(dir.path().join(f), "x").unwrap();
        }
        app.refresh_all();
        app.handle_key(key(KeyCode::F(10)));
        type_str(&mut app, "LOG");
        let p = &app.panels[0];
        let names: Vec<&str> = p
            .visible()
            .iter()
            .map(|&i| p.provider.items()[i].name.as_str())
            .collect();
        assert_eq!(names, ["..", "b.log", "c.log"], "any case, '..' stays");
        assert_eq!(
            p.provider.items()[p.cursor].name,
            "b.log",
            "cursor on the first match"
        );
        // Arrows move through matches only; d.txt between them is never landed on.
        app.handle_key(key(KeyCode::Down));
        app.handle_key(key(KeyCode::Down));
        assert_eq!(
            app.panels[0].provider.items()[app.panels[0].cursor].name,
            "c.log"
        );
        // Enter keeps the filter and leaves the box; it does not open the file.
        app.handle_key(key(KeyCode::Enter));
        assert!(!app.panels[0].searching);
        assert_eq!(app.panels[0].filter, "LOG");
        // F8 F8 deletes what the cursor is on, and nothing the filter hid.
        app.handle_key(key(KeyCode::F(8)));
        app.handle_key(key(KeyCode::F(8)));
        assert!(!dir.path().join("c.log").exists());
        for kept in ["a.txt", "b.log", "d.txt"] {
            assert!(dir.path().join(kept).exists(), "{kept}");
        }
        // Esc on an empty command line clears a kept filter.
        app.handle_key(key(KeyCode::Esc));
        assert!(app.panels[0].filter.is_empty());
        assert_eq!(
            app.panels[0].visible().len(),
            app.panels[0].provider.items().len()
        );
    }

    #[test]
    fn typing_in_search_never_reaches_the_command_line() {
        let (_dir, mut app) = setup();
        app.handle_key(key(KeyCode::F(10)));
        type_str(&mut app, "rm");
        app.handle_key(key(KeyCode::Enter));
        assert!(app.cmdline.is_empty());
        assert!(
            app.pending_terminal.is_none(),
            "search text is not a shell command"
        );
    }

    #[test]
    fn a_filter_matching_nothing_refuses_to_act() {
        let (_dir, mut app) = setup();
        app.switch_source(0, Source::Performance).unwrap();
        app.handle_key(key(KeyCode::F(10)));
        type_str(&mut app, "zzzz");
        assert!(app.panels[0].visible().is_empty());
        assert!(!app.panels[0].has_selection());
        app.handle_key(key(KeyCode::Esc)); // clears
        app.handle_key(key(KeyCode::F(10)));
        type_str(&mut app, "zzzz");
        app.handle_key(key(KeyCode::Enter));
        app.handle_key(key(KeyCode::F(3)));
        assert!(
            app.popup.is_none(),
            "no info about a row that is not on screen"
        );
        let mut t = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 20)).unwrap();
        app.layout = Layout::Detail;
        t.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
        let text: String = t
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(text.contains("No match"), "the panel says why it is empty");
    }

    /// Two rows and an F5 that says what it acted on.
    struct Rows(Vec<crate::provider::Item>);
    impl Rows {
        fn new() -> Self {
            let item = |n: &str| crate::provider::Item {
                key: n.into(),
                name: n.into(),
                cols: vec![],
                kind: crate::provider::ItemKind::File,
            };
            Rows(vec![item("alpha"), item("beta")])
        }
    }
    impl Provider for Rows {
        fn source(&self) -> Source {
            Source::Services
        }
        fn title(&self) -> String {
            "rows".into()
        }
        fn columns(&self) -> Vec<crate::provider::Column> {
            vec![crate::provider::Column::new(
                "Name",
                ratatui::layout::Constraint::Fill(1),
            )]
        }
        fn items(&self) -> &[crate::provider::Item] {
            &self.0
        }
        fn refresh(&mut self) -> Result<()> {
            Ok(())
        }
        fn status(&self, _: usize) -> String {
            String::new()
        }
        fn activate(&mut self, _: usize) -> Result<Nav> {
            Ok(Nav::Stay)
        }
        fn action(&self, key: u8, _: usize) -> Option<crate::provider::ActionDef> {
            (key == 5).then(|| crate::provider::ActionDef::new("Poke"))
        }
        fn perform(&mut self, _: u8, idx: usize, _: &ActionCtx) -> Result<Outcome> {
            Ok(Outcome::Done(format!("poked {}", self.0[idx].name)))
        }
        fn details(&self, _: usize) -> Vec<(String, String)> {
            vec![]
        }
    }

    #[test]
    fn f_keys_refuse_when_the_filter_hides_every_row() {
        let (_dir, mut app) = setup();
        app.panels[0].provider = Box::new(Rows::new());
        app.handle_key(key(KeyCode::F(10)));
        type_str(&mut app, "bet");
        app.handle_key(key(KeyCode::F(5)));
        let said = app
            .jobs
            .verdict
            .as_ref()
            .map(|v| v.text.clone())
            .unwrap_or_default();
        assert!(said.contains("poked beta"), "acts on the match: {said}");
        app.handle_key(key(KeyCode::F(10)));
        type_str(&mut app, "zz"); // "betzz": nothing left on screen
        app.handle_key(key(KeyCode::F(5)));
        let said = app
            .message
            .as_ref()
            .map(|m| m.text.clone())
            .unwrap_or_default();
        assert!(!said.contains("poked"), "acted on a hidden row: {said}");
        assert!(said.contains("no row matches"), "{said}");
    }

    #[test]
    fn f10_searches_and_ctrl_q_quits_even_from_a_popup() {
        let (_dir, mut app) = setup();
        app.handle_key(key(KeyCode::F(10)));
        assert!(!app.quit);
        assert!(app.panels[0].searching);
        app.handle_key(key(KeyCode::Esc));
        app.handle_key(key(KeyCode::F(1)));
        app.handle_key(key(KeyCode::F(10)));
        assert!(
            !app.quit && app.popup.is_none(),
            "F10 closes a popup, never quits"
        );
        app.handle_key(ctrl('s'));
        app.handle_key(ctrl('q'));
        assert!(app.quit);
    }

    /// Do what main.rs does with a terminal round-trip, minus the terminal: run the command
    /// through `sh -c` in its folder, then hand the verdict back.
    fn run_pending(app: &mut App) -> TerminalRun {
        let run = app.pending_terminal.take().expect("a terminal round-trip");
        let ok = std::process::Command::new("sh")
            .arg("-c")
            .arg(&run.cmd)
            .current_dir(&run.cwd)
            .status()
            .unwrap()
            .success();
        let cmd = run.cmd.clone();
        let pause = run.pause;
        app.after_terminal(format!("exit ok: {ok}"), run.verify);
        TerminalRun {
            cmd,
            cwd: run.cwd,
            verify: None,
            pause,
            own_shell: false,
        }
    }

    fn verdict(app: &App) -> String {
        app.jobs
            .verdict
            .as_ref()
            .map(|v| v.text.clone())
            .unwrap_or_default()
    }

    fn use_editor(app: &mut App, cmd: &str) {
        app.config.editor = cmd.into();
        app.apply_config();
    }

    #[test]
    fn f4_edits_a_file_and_the_verdict_comes_from_the_file() {
        let (dir, mut app) = setup();
        use_editor(&mut app, "sed -i s/hello/bye/");
        select(&mut app, "a.txt");
        app.handle_key(key(KeyCode::F(4)));
        let run = run_pending(&mut app);
        assert!(
            !run.pause,
            "an editor is full screen: no 'press Enter' after it"
        );
        assert_eq!(fs::read_to_string(dir.path().join("a.txt")).unwrap(), "bye");
        assert!(verdict(&app).starts_with("Saved"), "{}", verdict(&app));

        // Quit without saving: exit 0, but nothing changed, and the verdict says so.
        use_editor(&mut app, "true");
        select(&mut app, "a.txt");
        app.handle_key(key(KeyCode::F(4)));
        run_pending(&mut app);
        assert!(verdict(&app).ends_with("unchanged"), "{}", verdict(&app));

        select(&mut app, "sub");
        assert!(
            app.key_available(0, 4).is_err(),
            "a folder is opened, not edited"
        );
    }

    fn names(app: &App, side: usize) -> Vec<String> {
        app.panels[side]
            .provider
            .items()
            .iter()
            .map(|i| i.name.clone())
            .collect()
    }

    #[test]
    fn ctrl_f_finds_nested_files_and_enter_shows_one_in_files() {
        let (dir, mut app) = setup();
        fs::create_dir_all(dir.path().join("sub/deep")).unwrap();
        fs::write(dir.path().join("sub/deep/needle.txt"), "x").unwrap();
        fs::write(dir.path().join("hay.txt"), "x").unwrap();
        app.handle_key(ctrl('f'));
        type_str(&mut app, "NEEDLE");
        app.handle_key(key(KeyCode::Enter));
        assert!(
            app.cmdline.is_empty(),
            "the pattern is not left as a shell command"
        );
        wait_jobs(&mut app);
        assert_eq!(app.panels[0].provider.source(), Source::Find);
        assert_eq!(names(&app, 0), ["sub/deep/needle.txt"]);
        let v = app
            .jobs
            .verdict
            .as_ref()
            .map(|v| v.text.clone())
            .unwrap_or_default();
        assert!(v.contains("1 found"), "{v}");

        // Enter: Files, in the folder that holds it, cursor on it.
        app.handle_key(key(KeyCode::Enter));
        let p = &app.panels[0];
        assert_eq!(p.provider.source(), Source::Files);
        assert_eq!(
            p.provider.current_dir().unwrap().canonicalize().unwrap(),
            dir.path().join("sub/deep").canonicalize().unwrap()
        );
        assert_eq!(p.provider.items()[p.cursor].name, "needle.txt");
    }

    #[test]
    fn backspace_leaves_results_for_the_folder_searched() {
        let (dir, mut app) = setup();
        app.handle_key(ctrl('f'));
        type_str(&mut app, "a.txt");
        app.handle_key(key(KeyCode::Enter));
        wait_jobs(&mut app);
        assert_eq!(names(&app, 0), ["a.txt"]);
        app.handle_key(key(KeyCode::Backspace));
        assert_eq!(app.panels[0].provider.source(), Source::Files);
        assert_eq!(app.panels[0].provider.current_dir(), Some(dir.path()));
    }

    #[test]
    fn find_needs_a_folder() {
        let (_dir, mut app) = setup();
        app.switch_source(0, Source::Performance).unwrap();
        app.handle_key(ctrl('f'));
        assert!(app.prompt.is_none());
        assert!(app.message.as_ref().is_some_and(|m| m.error));
        assert!(
            app.switch_source(0, Source::Find).is_err(),
            "Find is reached by searching, not from F2"
        );
    }

    #[test]
    fn a_panel_that_cannot_work_is_greyed_out_with_the_reason() {
        use ratatui::{Terminal, backend::TestBackend};
        let (_dir, mut app) = setup();
        app.probe = Probe::pinned(Caps {
            sudo: Cap::Missing("sudo is not installed".into()),
            systemd: Cap::Ok("x".into()),
            docker: Cap::Missing("docker is not installed".into()),
            llm: Cap::Ok("x".into()),
            k8s: Cap::Missing("kubectl is not installed".into()),
        });
        let err = app.switch_source(0, Source::Containers).unwrap_err();
        assert!(err.to_string().contains("docker is not installed"), "{err}");
        assert_eq!(
            app.panels[0].provider.source(),
            Source::Files,
            "panel unchanged"
        );

        // F2: the entry is there, greyed, saying why; Enter on it refuses.
        app.handle_key(key(KeyCode::F(2)));
        let at = Source::ALL
            .iter()
            .position(|s| *s == Source::Containers)
            .unwrap();
        if let Some(Popup::Source { selected }) = &mut app.popup {
            *selected = at;
        }
        let mut t = Terminal::new(TestBackend::new(120, 30)).unwrap();
        t.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
        let text: String = t
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(
            text.contains("docker is not installed"),
            "reason in the F2 list"
        );
        assert!(
            text.contains("✗sudo") || text.contains("✗ sudo"),
            "red badge in the top bar"
        );
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.panels[0].provider.source(), Source::Files);
        assert!(
            app.message
                .as_ref()
                .is_some_and(|m| m.error && m.text.contains("not installed"))
        );

        // A click on the badges says what they mean.
        let b = app.hit.badges;
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: b.x + 1,
            row: b.y,
            modifiers: KeyModifiers::NONE,
        });
        assert!(
            matches!(&app.popup, Some(Popup::Info { title, rows }) if title == "This system" && rows.len() == 4)
        );
    }

    /// A background `sleep` that is not our child (so nothing here has to reap it).
    /// `ignore_term` makes it shrug off SIGTERM, like a stuck process.
    fn orphan_sleep(ignore_term: bool) -> (u32, u64) {
        let trap = if ignore_term { "trap '' TERM; " } else { "" };
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("({trap}exec sleep 60) >/dev/null 2>&1 & echo $!"))
            .output()
            .unwrap();
        let pid: u32 = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap();
        let start = (0..100)
            .find_map(|_| {
                let s = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
                let st = crate::provider::processes::parse_stat(&s)?;
                // Wait for the exec: until then it is still the subshell.
                (st.comm == "sleep").then_some(st.start).or_else(|| {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    None
                })
            })
            .expect("sleep started");
        (pid, start)
    }

    fn select_key(app: &mut App, key: &str) {
        app.refresh_all();
        let p = &mut app.panels[app.active];
        p.cursor = p.index_of(key).expect(key);
    }

    #[test]
    fn f8_terms_a_process_and_the_verdict_is_that_it_is_gone() {
        use crate::provider::processes::alive;
        let (_dir, mut app) = setup();
        app.switch_source(0, Source::Processes).unwrap();
        let (pid, start) = orphan_sleep(false);
        select_key(&mut app, &format!("{pid}:{start}"));
        app.handle_key(key(KeyCode::F(8)));
        assert!(alive(pid, start), "first press only arms");
        app.handle_key(key(KeyCode::F(8)));
        wait_jobs(&mut app);
        assert!(!alive(pid, start));
        assert!(verdict(&app).ends_with("ended"), "{}", verdict(&app));
    }

    #[test]
    fn sigterm_ignored_is_reported_and_kill_is_a_separate_choice() {
        use crate::provider::processes::alive;
        let (_dir, mut app) = setup();
        app.switch_source(0, Source::Processes).unwrap();
        let (pid, start) = orphan_sleep(true);
        let k = format!("{pid}:{start}");
        select_key(&mut app, &k);
        app.handle_key(key(KeyCode::F(8)));
        app.handle_key(key(KeyCode::F(8)));
        wait_jobs(&mut app);
        assert!(alive(pid, start), "no automatic escalation to SIGKILL");
        let v = app.jobs.verdict.as_ref().unwrap();
        assert!(v.error && v.text.contains("F7 Kill"), "{}", v.text);
        select_key(&mut app, &k);
        app.handle_key(key(KeyCode::F(7)));
        app.handle_key(key(KeyCode::F(7)));
        wait_jobs(&mut app);
        assert!(!alive(pid, start));
    }

    #[test]
    fn this_app_cannot_be_ended_from_its_own_list() {
        let (_dir, mut app) = setup();
        app.switch_source(0, Source::Processes).unwrap();
        let me = std::process::id();
        let p = &mut app.panels[0];
        p.cursor = p
            .provider
            .items()
            .iter()
            .position(|i| i.key.starts_with(&format!("{me}:")))
            .unwrap();
        assert!(app.key_available(0, 8).is_err());
        assert!(app.key_available(0, 7).is_err());
    }

    #[test]
    fn a_share_path_mounts_or_explains_but_never_runs_as_a_command() {
        let (_dir, mut app) = setup();
        type_str(&mut app, r"cd \\nas-that-is-not-there\share");
        app.handle_key(key(KeyCode::Enter));
        match app.pending_terminal.take() {
            Some(run) => {
                assert!(
                    run.cmd.contains("mount"),
                    "a mount, not the path: {}",
                    run.cmd
                );
                assert!(app.after_open.is_some(), "opens it once mounted");
            }
            None => {
                let m = app
                    .message
                    .as_ref()
                    .map(|m| m.text.clone())
                    .unwrap_or_default();
                assert!(m.contains("cifs-utils"), "says what to install: {m}");
            }
        }
    }

    #[test]
    fn a_mounted_share_opens_only_when_the_check_passes() {
        let (dir, mut app) = setup();
        let sub = dir.path().join("sub");
        app.after_open = Some(sub.clone());
        app.after_terminal(
            "exit 1".into(),
            Some(Box::new(|| anyhow::bail!("not mounted"))),
        );
        assert_eq!(
            app.panels[0].provider.current_dir(),
            Some(dir.path()),
            "stays put"
        );
        assert!(
            app.after_open.is_none(),
            "a failed mount forgets where it was going"
        );

        app.after_open = Some(sub.clone());
        app.after_terminal("exit 0".into(), Some(Box::new(|| Ok("Mounted".into()))));
        assert_eq!(
            app.panels[0]
                .provider
                .current_dir()
                .map(|p| p.canonicalize().unwrap()),
            Some(sub.canonicalize().unwrap())
        );
    }

    #[test]
    fn panels_are_read_after_the_check_not_before() {
        let (dir, mut app) = setup();
        let p = dir.path().join("a.txt");
        app.after_terminal(
            "exit 0".into(),
            Some(Box::new(move || {
                fs::remove_file(&p)?;
                Ok("removed".into())
            })),
        );
        assert!(
            !app.panels[0]
                .provider
                .items()
                .iter()
                .any(|i| i.name == "a.txt"),
            "the listing shows a file the check had already removed"
        );
    }

    #[test]
    fn f4_quotes_hostile_file_names() {
        let (dir, mut app) = setup();
        let evil = "x'; touch PWNED; echo '";
        fs::write(dir.path().join(evil), "").unwrap();
        app.refresh_all();
        use_editor(&mut app, "true");
        select(&mut app, evil);
        app.handle_key(key(KeyCode::F(4)));
        run_pending(&mut app);
        assert!(
            !dir.path().join("PWNED").exists(),
            "the name ran as a command"
        );
    }

    #[test]
    fn delete_arms_on_first_press_and_acts_on_second() {
        let (dir, mut app) = setup();
        select(&mut app, "a.txt");
        app.handle_key(key(KeyCode::F(8)));
        assert!(app.armed.is_some());
        assert!(
            dir.path().join("a.txt").exists(),
            "first press must not delete"
        );
        app.handle_key(key(KeyCode::F(8)));
        assert!(!dir.path().join("a.txt").exists());
        assert!(app.armed.is_none());
    }

    #[test]
    fn any_other_key_disarms() {
        let (dir, mut app) = setup();
        select(&mut app, "a.txt");
        app.handle_key(key(KeyCode::F(8)));
        // Away and back to the same row (a.txt is last: Up first, then Down).
        app.handle_key(key(KeyCode::Up));
        app.handle_key(key(KeyCode::Down));
        assert_eq!(
            app.panels[0].provider.items()[app.panels[0].cursor].name,
            "a.txt"
        );
        app.handle_key(key(KeyCode::F(8)));
        assert!(
            dir.path().join("a.txt").exists(),
            "a disarmed F8 only re-arms"
        );
        assert!(app.armed.is_some());
    }

    #[test]
    fn a_folder_is_measured_shown_and_deleted_only_on_d() {
        let (dir, mut app) = setup();
        fs::create_dir_all(dir.path().join("sub/deep")).unwrap();
        fs::write(dir.path().join("sub/deep/x.bin"), vec![0u8; 3000]).unwrap();
        fs::write(dir.path().join("sub/y"), "y").unwrap();
        select(&mut app, "sub");
        app.handle_key(key(KeyCode::F(8)));
        assert!(
            app.armed.is_none(),
            "a folder is not armed: its dialog is the check"
        );
        wait_jobs(&mut app);
        let Some(Popup::Delete(plan)) = &app.popup else {
            panic!("the cost dialog");
        };
        assert_eq!((plan.cost.files, plan.cost.dirs), (2, 2));
        assert_eq!(plan.cost.largest[0].0, "sub/deep/x.bin");
        app.handle_key(key(KeyCode::Enter));
        assert!(app.popup.is_none());
        wait_jobs(&mut app); // a delete would run in the background: give it the chance
        assert!(
            dir.path().join("sub/deep/x.bin").exists(),
            "Enter is not a yes"
        );

        select(&mut app, "sub");
        app.handle_key(key(KeyCode::F(8)));
        wait_jobs(&mut app);
        app.handle_key(key(KeyCode::Char('d')));
        wait_jobs(&mut app);
        assert!(!dir.path().join("sub").exists());
        let v = app
            .jobs
            .verdict
            .as_ref()
            .map(|v| v.text.clone())
            .unwrap_or_default();
        assert!(v.starts_with("Deleted sub: 2 files, 2 folders"), "{v}");
        assert!(dir.path().join("a.txt").exists());
    }

    #[test]
    fn marked_items_with_a_folder_get_one_cost_dialog() {
        let (dir, mut app) = setup();
        fs::write(dir.path().join("sub/inner"), "x").unwrap();
        select(&mut app, "sub");
        app.handle_key(key(KeyCode::Insert)); // sub, then a.txt
        app.handle_key(key(KeyCode::Insert));
        app.handle_key(key(KeyCode::F(8))); // the first marked is a folder: no arming
        let again = app.jobs.running.len();
        app.handle_key(key(KeyCode::F(8)));
        assert_eq!(
            app.jobs.running.len(),
            again,
            "a second F8 while measuring is refused"
        );
        wait_jobs(&mut app);
        let Some(Popup::Delete(plan)) = &app.popup else {
            panic!("the cost dialog for the marked set");
        };
        assert_eq!(plan.roots.len(), 2);
        assert_eq!(plan.cost.files, 2, "a.txt and sub/inner");
        app.handle_key(key(KeyCode::Char('D')));
        wait_jobs(&mut app);
        assert!(!dir.path().join("sub").exists() && !dir.path().join("a.txt").exists());
    }

    #[test]
    fn copy_goes_into_the_other_panel() {
        let (dir, mut app) = setup();
        app.handle_key(key(KeyCode::Tab));
        select(&mut app, "sub");
        app.handle_key(key(KeyCode::Enter)); // right panel now in sub/
        app.handle_key(key(KeyCode::Tab));
        select(&mut app, "a.txt");
        app.handle_key(key(KeyCode::F(5)));
        app.handle_key(key(KeyCode::Enter)); // confirm the dialog
        wait_jobs(&mut app);
        assert_eq!(
            fs::read_to_string(dir.path().join("sub/a.txt")).unwrap(),
            "hello"
        );
        assert!(dir.path().join("a.txt").exists());
    }

    fn transfer(app: &App) -> Option<&crate::transfer::Transfer> {
        match &app.popup {
            Some(Popup::Transfer(t)) => Some(t),
            _ => None,
        }
    }

    /// a.txt ("hello") on the left; the right panel in sub/, which already has its own a.txt.
    fn clash() -> (tempfile::TempDir, App) {
        let (dir, mut app) = setup();
        fs::write(dir.path().join("sub/a.txt"), "old").unwrap();
        into_sub_on_the_right(&mut app);
        select(&mut app, "a.txt");
        (dir, app)
    }

    #[test]
    fn f5_asks_where_and_esc_copies_nothing() {
        let (dir, mut app) = setup();
        into_sub_on_the_right(&mut app);
        select(&mut app, "a.txt");
        app.handle_key(key(KeyCode::F(5)));
        let t = transfer(&app).expect("the dialog");
        assert!(
            t.target.ends_with("sub/"),
            "starts at the other panel: {}",
            t.target
        );
        app.handle_key(key(KeyCode::Esc));
        wait_jobs(&mut app);
        assert!(!dir.path().join("sub/a.txt").exists());
    }

    #[test]
    fn the_target_can_rename_on_the_way() {
        let (dir, mut app) = setup();
        into_sub_on_the_right(&mut app);
        select(&mut app, "a.txt");
        app.handle_key(key(KeyCode::F(5)));
        app.handle_key(ctrl('u'));
        type_str(&mut app, "sub/b.txt"); // relative to this panel
        app.handle_key(key(KeyCode::Enter));
        wait_jobs(&mut app);
        assert_eq!(
            fs::read_to_string(dir.path().join("sub/b.txt")).unwrap(),
            "hello"
        );
        assert!(!dir.path().join("sub/a.txt").exists());
    }

    #[test]
    fn a_taken_name_asks_and_skip_leaves_it_alone() {
        let (dir, mut app) = clash();
        app.handle_key(key(KeyCode::F(5)));
        app.handle_key(key(KeyCode::Enter));
        let c = transfer(&app)
            .and_then(|t| t.conflicts.first().cloned())
            .expect("asks first");
        assert!(c.can_overwrite);
        app.handle_key(key(KeyCode::Char('s')));
        wait_jobs(&mut app);
        assert_eq!(
            fs::read_to_string(dir.path().join("sub/a.txt")).unwrap(),
            "old"
        );
    }

    #[test]
    fn overwrite_replaces_only_when_chosen() {
        let (dir, mut app) = clash();
        app.handle_key(key(KeyCode::F(5)));
        app.handle_key(key(KeyCode::Enter));
        app.handle_key(key(KeyCode::Char('o')));
        wait_jobs(&mut app);
        assert_eq!(
            fs::read_to_string(dir.path().join("sub/a.txt")).unwrap(),
            "hello"
        );
        assert!(
            !dir.path().join("sub/.a.txt.drax-partial").exists(),
            "no temp left behind"
        );
    }

    #[test]
    fn rename_offers_a_free_name_and_keeps_both() {
        let (dir, mut app) = clash();
        app.handle_key(key(KeyCode::F(5)));
        app.handle_key(key(KeyCode::Enter));
        app.handle_key(key(KeyCode::Char('r')));
        assert!(transfer(&app).unwrap().target.ends_with("a (1).txt"));
        app.handle_key(key(KeyCode::Enter));
        wait_jobs(&mut app);
        assert_eq!(
            fs::read_to_string(dir.path().join("sub/a.txt")).unwrap(),
            "old"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("sub/a (1).txt")).unwrap(),
            "hello"
        );
        let v = app
            .jobs
            .verdict
            .as_ref()
            .map(|v| v.text.clone())
            .unwrap_or_default();
        assert!(v.contains("a.txt as a (1).txt"), "says where it went: {v}");
    }

    #[test]
    fn move_over_a_file_needs_the_same_yes() {
        let (dir, mut app) = clash();
        app.handle_key(key(KeyCode::F(6)));
        app.handle_key(key(KeyCode::Enter));
        assert!(transfer(&app).is_some_and(|t| !t.conflicts.is_empty()));
        app.handle_key(key(KeyCode::Char('o')));
        wait_jobs(&mut app);
        assert_eq!(
            fs::read_to_string(dir.path().join("sub/a.txt")).unwrap(),
            "hello"
        );
        assert!(!dir.path().join("a.txt").exists(), "moved, not copied");
    }

    #[test]
    fn with_confirm_off_f5_copies_at_once_but_a_clash_still_asks() {
        let (dir, mut app) = setup();
        app.config.confirm_transfer = false;
        into_sub_on_the_right(&mut app);
        select(&mut app, "a.txt");
        app.handle_key(key(KeyCode::F(5)));
        assert!(app.popup.is_none(), "no dialog");
        wait_jobs(&mut app);
        assert!(dir.path().join("sub/a.txt").exists());
        fs::write(dir.path().join("sub/a.txt"), "old").unwrap();
        select(&mut app, "a.txt");
        app.handle_key(key(KeyCode::F(5)));
        assert!(
            transfer(&app).is_some_and(|t| !t.conflicts.is_empty()),
            "never silent"
        );
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(
            fs::read_to_string(dir.path().join("sub/a.txt")).unwrap(),
            "old"
        );
    }

    fn marked_names(app: &App, side: usize) -> Vec<String> {
        let p = &app.panels[side];
        p.marked()
            .iter()
            .map(|&i| p.provider.items()[i].name.clone())
            .collect()
    }

    /// Left: a.txt b.txt c.txt x.log y.log; right panel in sub/.
    fn many() -> (tempfile::TempDir, App) {
        let (dir, mut app) = setup();
        for f in ["b.txt", "c.txt", "x.log", "y.log"] {
            fs::write(dir.path().join(f), f).unwrap();
        }
        app.refresh_all();
        into_sub_on_the_right(&mut app);
        (dir, app)
    }

    #[test]
    fn insert_marks_and_f5_copies_every_marked_item() {
        let (dir, mut app) = many();
        select(&mut app, "a.txt");
        app.handle_key(key(KeyCode::Insert)); // marks a.txt, moves to b.txt
        app.handle_key(key(KeyCode::Insert)); // marks b.txt
        assert_eq!(marked_names(&app, 0), ["a.txt", "b.txt"]);
        app.handle_key(key(KeyCode::F(5)));
        assert_eq!(transfer(&app).map(|t| t.items.len()), Some(2));
        app.handle_key(key(KeyCode::Enter));
        wait_jobs(&mut app);
        assert!(dir.path().join("sub/a.txt").exists() && dir.path().join("sub/b.txt").exists());
        assert!(!dir.path().join("sub/c.txt").exists(), "unmarked stays");
        assert!(
            app.panels[0].marks.is_empty(),
            "marks go once the job is handed over"
        );
        let v = app
            .jobs
            .verdict
            .as_ref()
            .map(|v| v.text.clone())
            .unwrap_or_default();
        assert!(v.starts_with("Copied 2 items"), "{v}");
    }

    #[test]
    fn plus_marks_by_pattern_and_f8_deletes_them_after_arming() {
        let (dir, mut app) = many();
        type_str(&mut app, "+");
        assert!(
            app.prompt.is_some(),
            "+ on an empty line asks for a pattern"
        );
        type_str(&mut app, "*.log");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(marked_names(&app, 0), ["x.log", "y.log"]);
        app.handle_key(key(KeyCode::F(8)));
        assert!(dir.path().join("x.log").exists(), "first press only arms");
        app.handle_key(key(KeyCode::F(8)));
        assert!(!dir.path().join("x.log").exists() && !dir.path().join("y.log").exists());
        assert!(dir.path().join("a.txt").exists());
    }

    #[test]
    fn several_with_a_taken_name_can_skip_just_that_one() {
        let (dir, mut app) = many();
        fs::write(dir.path().join("sub/a.txt"), "old").unwrap();
        select(&mut app, "a.txt");
        app.handle_key(key(KeyCode::Insert));
        app.handle_key(key(KeyCode::Insert));
        app.handle_key(key(KeyCode::F(5)));
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(
            transfer(&app).map(|t| t.conflicts.len()),
            Some(1),
            "one of two taken"
        );
        app.handle_key(key(KeyCode::Char('s')));
        wait_jobs(&mut app);
        assert_eq!(
            fs::read_to_string(dir.path().join("sub/a.txt")).unwrap(),
            "old"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("sub/b.txt")).unwrap(),
            "b.txt"
        );
    }

    #[test]
    fn several_with_a_taken_name_can_overwrite_those() {
        let (dir, mut app) = many();
        fs::write(dir.path().join("sub/a.txt"), "old").unwrap();
        select(&mut app, "a.txt");
        app.handle_key(key(KeyCode::Insert));
        app.handle_key(key(KeyCode::Insert));
        app.handle_key(key(KeyCode::F(6)));
        app.handle_key(key(KeyCode::Enter));
        app.handle_key(key(KeyCode::Char('o')));
        wait_jobs(&mut app);
        assert_eq!(
            fs::read_to_string(dir.path().join("sub/a.txt")).unwrap(),
            "hello"
        );
        assert!(!dir.path().join("a.txt").exists() && !dir.path().join("b.txt").exists());
    }

    #[test]
    fn one_item_keys_refuse_while_marks_exist_and_esc_clears() {
        let (_dir, mut app) = many();
        select(&mut app, "a.txt");
        app.handle_key(KeyEvent {
            modifiers: KeyModifiers::SHIFT,
            ..key(KeyCode::Down)
        });
        assert_eq!(
            marked_names(&app, 0),
            ["a.txt"],
            "Shift+Down marks as it moves"
        );
        let why = app.key_available(0, 4).unwrap_err();
        assert!(why.contains("works on one item"), "{why}");
        app.handle_key(key(KeyCode::Esc));
        assert!(app.panels[0].marks.is_empty());
        assert!(app.key_available(0, 4).is_ok());
    }

    #[test]
    fn star_inverts_and_dotdot_never_marks() {
        let (_dir, mut app) = many();
        type_str(&mut app, "*");
        let names = marked_names(&app, 0);
        assert!(!names.iter().any(|n| n == ".."), "{names:?}");
        assert_eq!(names.len(), app.panels[0].provider.items().len() - 1);
        // Inside a command, + - * are just characters.
        app.handle_key(key(KeyCode::Esc));
        type_str(&mut app, "ls *+-");
        assert_eq!(app.cmdline, "ls *+-");
        assert!(app.panels[0].marks.is_empty());
    }

    #[test]
    fn marks_do_not_follow_you_into_another_folder() {
        let (_dir, mut app) = many();
        select(&mut app, "a.txt");
        app.handle_key(key(KeyCode::Insert));
        select(&mut app, "sub");
        app.handle_key(key(KeyCode::Enter));
        assert!(app.panels[0].marks.is_empty());
    }

    #[test]
    fn mkdir_asks_for_a_name_in_the_command_line() {
        let (dir, mut app) = setup();
        app.handle_key(key(KeyCode::F(7)));
        assert!(app.prompt.is_some());
        type_str(&mut app, "new");
        app.handle_key(key(KeyCode::Enter));
        assert!(dir.path().join("new").is_dir());
    }

    #[test]
    fn copy_is_withheld_when_the_other_panel_is_not_a_folder() {
        let (dir, mut app) = setup();
        app.switch_source(1, Source::Apps).unwrap();
        select(&mut app, "a.txt");
        assert!(app.key_available(0, 5).is_err());
        app.handle_key(key(KeyCode::F(5)));
        assert!(app.message.as_ref().is_some_and(|m| m.error));
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn command_line_cd_and_commands() {
        let (dir, mut app) = setup();
        type_str(&mut app, "cd sub");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(
            app.panels[0].provider.current_dir(),
            Some(dir.path().join("sub").canonicalize().unwrap().as_path())
        );
        type_str(&mut app, "ls -la");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(
            app.pending_terminal.as_ref().map(|r| r.cmd.as_str()),
            Some("ls -la")
        );
    }

    #[test]
    fn frame_renders_shell_and_listing() {
        use ratatui::{Terminal, backend::TestBackend};
        let (_dir, mut app) = setup();
        let mut t = Terminal::new(TestBackend::new(100, 30)).unwrap();
        t.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
        let text: String = t
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        for want in ["a.txt", "►SUB-DIR◄", "Search", "Source", "Delete"] {
            assert!(text.contains(want), "missing {want}");
        }
    }

    #[test]
    fn hostile_file_names_are_sanitised() {
        let (dir, mut app) = setup();
        fs::write(dir.path().join("evil\x1b]0;pwned\x07"), "").unwrap();
        app.refresh_all();
        assert!(
            app.panels[0]
                .provider
                .items()
                .iter()
                .all(|i| !i.name.chars().any(char::is_control))
        );
    }

    #[test]
    fn performance_detail_draws_cores_and_graph() {
        use ratatui::{Terminal, backend::TestBackend};
        let (_dir, mut app) = setup();
        app.switch_source(0, Source::Performance).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(30));
        app.refresh_all();
        app.layout = Layout::Detail;
        // Small terminals must not panic; big ones show the per-core meters and the time axis.
        for (w, h) in [(40, 10), (120, 40)] {
            let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
            t.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
            let text: String = t
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|c| c.symbol())
                .collect();
            if w == 120 {
                assert!(text.contains("Busy now"), "facts beside the graph");
                assert!(text.contains("Cores"), "CPU facts");
                assert!(text.contains("-2m"), "the graph's time axis");
            }
        }
    }

    #[test]
    fn f9_detail_layout_withholds_copy_and_shows_details() {
        use ratatui::{Terminal, backend::TestBackend};
        let (dir, mut app) = setup();
        select(&mut app, "a.txt");
        app.handle_key(key(KeyCode::F(9)));
        assert_eq!(app.layout, Layout::Detail);
        assert!(
            app.key_available(0, 5).is_err(),
            "copy target is off screen"
        );
        app.handle_key(key(KeyCode::F(5)));
        assert!(!dir.path().join("sub/a.txt").exists());
        let mut t = Terminal::new(TestBackend::new(100, 30)).unwrap();
        t.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
        let text: String = t
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(text.contains("5 bytes"), "details pane shows the size");
        assert!(text.contains("-rw"), "details pane shows the mode");
        app.handle_key(key(KeyCode::F(9)));
        app.handle_key(key(KeyCode::F(9)));
        assert_eq!(app.layout, Layout::Split);
    }

    #[test]
    fn f3_is_the_shells_and_works_in_every_provider() {
        let (_dir, mut app) = setup();
        // Regular file -> F3 View (syntax-highlighted file viewer carrying metadata & content).
        select(&mut app, "a.txt");
        app.handle_key(key(KeyCode::F(3)));
        assert!(
            matches!(&app.popup, Some(Popup::FileView(fv)) if fv.meta.iter().any(|(k, _)| k == "Mode"))
        );
        let view_screen = draw(&mut app);
        assert!(view_screen.contains("hello"), "{view_screen}");
        app.handle_key(key(KeyCode::Esc));
        assert!(app.popup.is_none());

        // Directory -> F3 Info metadata popup.
        select(&mut app, "sub");
        app.handle_key(key(KeyCode::F(3)));
        assert!(
            matches!(&app.popup, Some(Popup::Info { rows, .. }) if rows.iter().any(|(k, _)| k == "Mode"))
        );
        app.handle_key(key(KeyCode::Esc));
        assert!(app.popup.is_none());
    }

    /// A provider that hands work to the terminal and then reports it did not take.
    struct Liar;
    impl Provider for Liar {
        fn source(&self) -> Source {
            Source::Services
        }
        fn title(&self) -> String {
            "liar".into()
        }
        fn columns(&self) -> Vec<crate::provider::Column> {
            vec![]
        }
        fn items(&self) -> &[crate::provider::Item] {
            &[]
        }
        fn refresh(&mut self) -> Result<()> {
            Ok(())
        }
        fn status(&self, _: usize) -> String {
            String::new()
        }
        fn activate(&mut self, _: usize) -> Result<Nav> {
            Ok(Nav::Stay)
        }
        fn action(&self, key: u8, _: usize) -> Option<crate::provider::ActionDef> {
            (key == 5).then(|| crate::provider::ActionDef::new("Start"))
        }
        fn perform(&mut self, _: u8, _: usize, _: &ActionCtx) -> Result<Outcome> {
            Ok(Outcome::RunInTerminal(
                TerminalRun::new("true", "/")
                    .verify(Box::new(|| Err(anyhow::anyhow!("x is failed after start")))),
            ))
        }
        fn details(&self, _: usize) -> Vec<(String, String)> {
            vec![]
        }
    }

    #[test]
    fn exit_zero_is_not_the_verdict_the_check_is() {
        let (_dir, mut app) = setup();
        app.panels[0].provider = Box::new(Liar);
        app.handle_key(key(KeyCode::F(5)));
        let run = app.pending_terminal.take().unwrap();
        app.after_terminal("`true` exited 0".into(), run.verify);
        let v = app.jobs.verdict.as_ref().expect("verdict in the news bar");
        assert!(
            v.error && v.text.contains("failed after start"),
            "{}",
            v.text
        );
    }

    fn wait_jobs(app: &mut App) {
        let start = Instant::now();
        while !app.jobs.running.is_empty() && start.elapsed().as_secs() < 10 {
            app.tick();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        app.tick();
        assert!(app.jobs.running.is_empty(), "jobs did not finish");
    }

    fn into_sub_on_the_right(app: &mut App) {
        app.handle_key(key(KeyCode::Tab));
        select(app, "sub");
        app.handle_key(key(KeyCode::Enter));
        app.handle_key(key(KeyCode::Tab));
    }

    #[test]
    fn copy_runs_as_a_job_and_lands_a_verdict() {
        let (dir, mut app) = setup();
        fs::create_dir(dir.path().join("tree")).unwrap();
        fs::write(dir.path().join("tree/big"), vec![7u8; 3 << 20]).unwrap();
        app.refresh_all();
        into_sub_on_the_right(&mut app);
        select(&mut app, "tree");
        app.handle_key(key(KeyCode::F(5)));
        app.handle_key(key(KeyCode::Enter)); // confirm the dialog
        assert_eq!(
            app.jobs.running.len(),
            1,
            "copy is a job, not a blocking call"
        );
        // The row is busy while it runs: a second F5 on it is refused.
        // The job stays in `running` until a tick lands it, so this is deterministic.
        app.handle_key(key(KeyCode::F(5)));
        assert!(
            app.message
                .as_ref()
                .is_some_and(|m| m.text.starts_with("busy:")),
            "busy row must refuse"
        );
        assert_eq!(app.jobs.running.len(), 1, "no second job on a busy row");
        wait_jobs(&mut app);
        assert_eq!(
            fs::read(dir.path().join("sub/tree/big")).unwrap().len(),
            3 << 20
        );
        let v = app.jobs.verdict.as_ref().expect("verdict");
        assert!(!v.error && v.text.contains("3.0 MB"), "{}", v.text);
    }

    #[test]
    fn ctrl_c_cancels_a_running_copy_job() {
        let (dir, mut app) = setup();
        fs::create_dir(dir.path().join("tree")).unwrap();
        fs::write(dir.path().join("tree/f"), vec![1u8; 1 << 20]).unwrap();
        app.refresh_all();
        into_sub_on_the_right(&mut app);
        select(&mut app, "tree");
        app.handle_key(key(KeyCode::F(5)));
        app.handle_key(key(KeyCode::Enter)); // confirm the dialog
        app.handle_key(KeyEvent {
            modifiers: KeyModifiers::CONTROL,
            ..key(KeyCode::Char('c'))
        });
        assert!(
            app.jobs.running[0].cancel_requested(),
            "Ctrl+C reaches the job"
        );
        wait_jobs(&mut app);
        // Whether it stopped before or during the copy, nothing partial may remain.
        assert!(
            !dir.path().join("sub/tree").exists(),
            "partial copy left behind"
        );
        assert!(dir.path().join("tree/f").exists(), "source untouched");
    }

    #[test]
    fn arming_follows_the_item_when_rows_shift() {
        let (dir, mut app) = setup();
        select(&mut app, "a.txt");
        app.handle_key(key(KeyCode::F(8)));
        // Something else appears above a.txt between the two presses (another shell, a job).
        fs::write(dir.path().join("0-new.txt"), "").unwrap();
        app.panels[0].refresh().unwrap();
        app.handle_key(key(KeyCode::F(8)));
        assert!(
            !dir.path().join("a.txt").exists(),
            "the armed item is deleted"
        );
        assert!(
            dir.path().join("0-new.txt").exists(),
            "not the one that moved into its row"
        );
    }

    #[test]
    fn an_armed_item_that_vanishes_is_not_replaced_by_its_neighbour() {
        let (dir, mut app) = setup();
        fs::write(dir.path().join("b.txt"), "").unwrap();
        app.refresh_all();
        select(&mut app, "a.txt");
        app.handle_key(key(KeyCode::F(8)));
        // Deleted elsewhere between the presses; the cursor falls onto a neighbour.
        fs::remove_file(dir.path().join("a.txt")).unwrap();
        app.panels[0].refresh().unwrap();
        app.handle_key(key(KeyCode::F(8)));
        assert!(
            dir.path().join("b.txt").exists(),
            "the neighbour was never armed"
        );
        assert!(
            app.armed.is_some(),
            "the second press arms the new row instead"
        );
    }

    fn run_line(app: &mut App, line: &str) {
        type_str(app, line);
        app.handle_key(key(KeyCode::Enter));
        app.pending_terminal = None; // as if it ran
    }

    #[test]
    fn ctrl_e_and_ctrl_x_walk_the_command_history() {
        let (_dir, mut app) = setup();
        run_line(&mut app, "echo one");
        run_line(&mut app, " echo secret");
        run_line(&mut app, "echo two");
        type_str(&mut app, "draft");
        app.handle_key(ctrl('e'));
        assert_eq!(app.cmdline, "echo two");
        app.handle_key(ctrl('e'));
        assert_eq!(
            app.cmdline, "echo one",
            "the leading-space command was not kept"
        );
        app.handle_key(ctrl('x'));
        app.handle_key(ctrl('x'));
        assert_eq!(app.cmdline, "draft", "what was typed comes back");
    }

    #[test]
    fn alt_f8_picks_a_command_into_the_line_without_running_it() {
        let (_dir, mut app) = setup();
        run_line(&mut app, "make test");
        run_line(&mut app, "ls -la");
        app.handle_key(KeyEvent {
            modifiers: KeyModifiers::ALT,
            ..key(KeyCode::F(8))
        });
        assert!(matches!(
            app.popup,
            Some(Popup::History { selected: 1, .. })
        ));
        app.handle_key(key(KeyCode::Up));
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.cmdline, "make test");
        assert!(app.popup.is_none());
        assert!(app.pending_terminal.is_none(), "picked, not run");
        assert!(app.armed.is_none(), "Alt+F8 is not F8 Delete");
    }

    #[test]
    fn ctrl_o_hands_the_terminal_to_a_shell_in_the_panels_folder() {
        let (dir, mut app) = setup();
        app.handle_key(ctrl('o'));
        let run = app.pending_terminal.take().expect("a shell");
        assert!(run.own_shell && !run.pause);
        assert_eq!(run.cwd, dir.path());
        assert!(app.popup.is_none(), "Ctrl+O no longer opens settings");
        app.handle_key(ctrl('s'));
        assert!(matches!(app.popup, Some(Popup::Settings(_))));
    }

    #[test]
    fn panels_do_not_jump_when_news_comes_and_goes() {
        use ratatui::{Terminal, backend::TestBackend};
        let (_dir, mut app) = setup();
        let mut t = Terminal::new(TestBackend::new(100, 30)).unwrap();
        t.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
        let quiet = app.hit.lists[0];
        let text: String = t
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(text.contains("░▒▓"), "the ticker fills the quiet bar");
        app.jobs.verdict = Some(crate::jobs::Verdict {
            text: "Copied x".into(),
            error: false,
            at: Instant::now(),
        });
        t.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
        assert_eq!(app.hit.lists[0], quiet, "the panel moved when news arrived");
        let text: String = t
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(
            text.contains("Copied x") && !text.contains("░▒▓"),
            "news replaces it"
        );
    }

    #[test]
    fn the_cursor_steps_over_section_headers() {
        let (_dir, mut app) = setup();
        app.switch_source(0, Source::Performance).unwrap();
        let key_at = |app: &App| {
            app.panels[0].provider.items()[app.panels[0].cursor]
                .key
                .clone()
        };
        assert_eq!(key_at(&app), "cpu", "opens on CPU, not on its header");
        app.handle_key(key(KeyCode::Up));
        assert_eq!(key_at(&app), "cpu", "nothing selectable above CPU");
        app.handle_key(key(KeyCode::Down)); // load
        app.handle_key(key(KeyCode::Down)); // over the Cores header
        assert!(key_at(&app).starts_with("cores:0-"), "{}", key_at(&app));
    }

    #[test]
    fn holding_backspace_stops_at_an_empty_line() {
        let (dir, mut app) = setup();
        select(&mut app, "sub");
        app.handle_key(key(KeyCode::Enter));
        let sub = app.panels[0].provider.current_dir().unwrap().to_path_buf();
        type_str(&mut app, "ls");
        for _ in 0..6 {
            app.handle_key(key(KeyCode::Backspace)); // a held key: 2 deletes, 4 repeats
        }
        assert!(app.cmdline.is_empty());
        assert_eq!(
            app.panels[0].provider.current_dir(),
            Some(sub.as_path()),
            "stayed put"
        );
        assert!(
            app.message
                .as_ref()
                .is_some_and(|m| m.text.contains("Backspace again"))
        );

        // Released and pressed again after a pause: up a folder, as before.
        app.backspace_guard = Some(Instant::now() - BACKSPACE_HOLD);
        app.handle_key(key(KeyCode::Backspace));
        assert_eq!(app.panels[0].provider.current_dir(), Some(dir.path()));

        // Any other key in between ends the guard at once.
        select(&mut app, "sub");
        app.handle_key(key(KeyCode::Enter));
        type_str(&mut app, "x");
        app.handle_key(key(KeyCode::Backspace));
        app.handle_key(key(KeyCode::Down));
        app.handle_key(key(KeyCode::Backspace));
        assert_eq!(app.panels[0].provider.current_dir(), Some(dir.path()));
    }

    #[test]
    fn ctrl_c_never_quits() {
        let (_dir, mut app) = setup();
        type_str(&mut app, "ls");
        app.handle_key(KeyEvent {
            modifiers: KeyModifiers::CONTROL,
            ..key(KeyCode::Char('c'))
        });
        assert!(!app.quit);
        assert!(app.cmdline.is_empty());
    }

    #[test]
    fn ctrl_t_switches_skin() {
        let (_dir, mut app) = setup();
        let before = app.theme.name;
        app.handle_key(KeyEvent {
            modifiers: KeyModifiers::CONTROL,
            ..key(KeyCode::Char('t'))
        });
        assert_ne!(app.theme.name, before);
        assert!(app.cmdline.is_empty(), "ctrl+t is not typed");
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent {
            modifiers: KeyModifiers::CONTROL,
            ..key(KeyCode::Char(c))
        }
    }

    fn draw(app: &mut App) -> String {
        use ratatui::{Terminal, backend::TestBackend};
        let mut t = Terminal::new(TestBackend::new(100, 30)).unwrap();
        t.draw(|f| crate::ui::draw(f, app)).unwrap();
        t.backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect()
    }

    fn with_config(text: Option<&str>) -> (tempfile::TempDir, PathBuf, App) {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.txt"), "hello").unwrap();
        fs::write(dir.path().join(".hidden"), "").unwrap();
        let cfg = dir.path().join(".cfg/config.toml");
        if let Some(t) = text {
            fs::create_dir_all(cfg.parent().unwrap()).unwrap();
            fs::write(&cfg, t).unwrap();
        }
        let app = App::new(dir.path().to_path_buf(), cfg.clone()).unwrap();
        (dir, cfg, app)
    }

    #[test]
    fn settings_change_applies_now_and_is_saved() {
        let (_dir, cfg, mut app) = with_config(None);
        assert_eq!(app.theme.name, "Ubuntu");
        app.handle_key(ctrl('s'));
        assert!(matches!(app.popup, Some(Popup::Settings(_))));
        assert!(draw(&mut app).contains("Hidden files"));
        app.handle_key(key(KeyCode::Down)); // Skin
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.theme.name, "Classic", "applies at once");
        let saved = fs::read_to_string(&cfg).unwrap();
        assert!(saved.contains("skin = \"classic\""), "{saved}");
        // A fresh start reads it back.
        let again = App::new(PathBuf::from("/"), cfg).unwrap();
        assert_eq!(again.theme.name, "Classic");
    }

    #[test]
    fn hidden_files_setting_filters_the_listing() {
        let (_dir, _cfg, mut app) = with_config(None);
        let names = |app: &App| -> Vec<String> {
            app.panels[0]
                .provider
                .items()
                .iter()
                .map(|i| i.name.clone())
                .collect()
        };
        assert!(names(&app).contains(&".hidden".to_string()));
        app.handle_key(ctrl('s'));
        let hidden_idx = crate::settings::Setting::ALL
            .iter()
            .position(|s| *s == crate::settings::Setting::Hidden)
            .unwrap();
        for _ in 0..hidden_idx {
            app.handle_key(key(KeyCode::Down));
        }
        app.handle_key(key(KeyCode::Enter)); // Hidden files: shown -> hidden
        assert!(!names(&app).contains(&".hidden".to_string()));
        assert!(
            names(&app).contains(&"..".to_string()),
            "the way up is not hidden"
        );
    }

    #[test]
    fn editor_is_typed_and_empty_means_auto() {
        let (_dir, cfg, mut app) = with_config(None);
        app.handle_key(ctrl('s'));
        app.handle_key(key(KeyCode::Enter)); // Editor: start typing
        type_str(&mut app, "micro");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.config.resolved_editor(), ("micro".into(), "settings"));
        assert!(
            fs::read_to_string(&cfg)
                .unwrap()
                .contains("editor = \"micro\"")
        );
        assert!(
            app.cmdline.is_empty(),
            "typing went to the popup, not the command line"
        );
    }

    #[test]
    fn a_broken_config_warns_and_is_left_alone() {
        let broken = "skin = \"classic\nmouse = tru";
        let (_dir, cfg, mut app) = with_config(Some(broken));
        assert!(
            app.message
                .as_ref()
                .is_some_and(|m| m.error && m.text.contains("not valid"))
        );
        app.handle_key(ctrl('t')); // tries to save a skin change
        assert_eq!(
            fs::read_to_string(&cfg).unwrap(),
            broken,
            "never overwritten"
        );
    }

    #[test]
    fn mouse_clicks_open_settings_select_rows_and_press_keys() {
        use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        let (dir, _cfg, mut app) = with_config(None);
        let click = |app: &mut App, column, row| {
            app.handle_mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column,
                row,
                modifiers: KeyModifiers::NONE,
            })
        };
        draw(&mut app);
        let b = app.hit.settings_button;
        click(&mut app, b.x + 1, b.y);
        assert!(matches!(app.popup, Some(Popup::Settings(_))));
        click(&mut app, b.x + 1, b.y);
        assert!(app.popup.is_none(), "the button toggles");

        // Click the row of a.txt in the right panel: it becomes active and selected.
        draw(&mut app);
        let list = app.hit.lists[1].unwrap();
        let idx = app.panels[1].index_of("a.txt").unwrap() as u16;
        click(&mut app, list.x + 2, list.y + 1 + idx);
        assert_eq!(app.active, 1);
        assert_eq!(app.panels[1].cursor, idx as usize);

        // Click F8 twice: arms, then deletes. Same grammar as the key.
        let kb = app.hit.keybar;
        let f8 = kb.x + 7 * app.hit.key_cell + 1;
        click(&mut app, f8, kb.y);
        assert!(dir.path().join("a.txt").exists(), "first click only arms");
        click(&mut app, f8, kb.y);
        assert!(!dir.path().join("a.txt").exists());
    }

    fn mouse(app: &mut App, button: MouseButton, column: u16, row: u16) {
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(button),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        });
    }

    /// Screen position of a row in panel `side` (after a draw).
    fn row_at(app: &App, side: usize, name: &str) -> (u16, u16) {
        let list = app.hit.lists[side].unwrap();
        let p = &app.panels[side];
        let idx = p.index_of(name).unwrap() - p.state.offset();
        (list.x + 2, list.y + 1 + idx as u16)
    }

    #[test]
    fn double_click_enters_a_folder_and_goes_back_up_on_dotdot() {
        let (dir, mut app) = setup();
        draw(&mut app);
        let (x, y) = row_at(&app, 0, "sub");
        mouse(&mut app, MouseButton::Left, x, y);
        assert_eq!(
            app.panels[0].provider.current_dir(),
            Some(dir.path()),
            "one click selects"
        );
        mouse(&mut app, MouseButton::Left, x, y);
        let here = app.panels[0].provider.current_dir().unwrap().to_path_buf();
        assert!(
            here.ends_with("sub"),
            "double click opens it: {}",
            here.display()
        );
        draw(&mut app);
        let (x, y) = row_at(&app, 0, "..");
        mouse(&mut app, MouseButton::Left, x, y);
        mouse(&mut app, MouseButton::Left, x, y);
        assert_eq!(
            app.panels[0].provider.current_dir(),
            Some(dir.path()),
            "up again"
        );
    }

    #[test]
    fn slow_or_different_clicks_only_select() {
        let (dir, mut app) = setup();
        draw(&mut app);
        let (x, y) = row_at(&app, 0, "sub");
        mouse(&mut app, MouseButton::Left, x, y);
        app.last_click = app
            .last_click
            .map(|(_, s, i)| (Instant::now() - DOUBLE_CLICK, s, i));
        mouse(&mut app, MouseButton::Left, x, y);
        assert_eq!(
            app.panels[0].provider.current_dir(),
            Some(dir.path()),
            "too slow"
        );
        let (xa, ya) = row_at(&app, 0, "a.txt");
        mouse(&mut app, MouseButton::Left, xa, ya);
        mouse(&mut app, MouseButton::Left, x, y);
        assert_eq!(
            app.panels[0].provider.current_dir(),
            Some(dir.path()),
            "two rows"
        );
    }

    #[test]
    fn right_click_does_what_esc_does() {
        let (_dir, mut app) = setup();
        draw(&mut app);
        app.handle_key(key(KeyCode::F(1)));
        mouse(&mut app, MouseButton::Right, 5, 5);
        assert!(app.popup.is_none(), "closes a popup");
        select(&mut app, "a.txt");
        app.handle_key(key(KeyCode::Insert));
        mouse(&mut app, MouseButton::Right, 5, 5);
        assert!(app.panels[0].marks.is_empty(), "clears marks");
        let before = app.panels[0].cursor;
        mouse(&mut app, MouseButton::Right, 5, 5);
        assert_eq!(app.panels[0].cursor, before, "never moves the cursor");
    }

    #[test]
    fn settings_rows_select_on_click_and_change_on_double_click() {
        let (_dir, _cfg, mut app) = with_config(None);
        app.handle_key(ctrl('s'));
        draw(&mut app);
        let rows = app.hit.settings_rows.expect("rows on screen");
        let skin = crate::settings::Setting::ALL
            .iter()
            .position(|s| *s == crate::settings::Setting::Skin)
            .unwrap() as u16;
        let before = app.theme.name;
        mouse(&mut app, MouseButton::Left, rows.x + 3, rows.y + skin);
        assert!(matches!(&app.popup, Some(Popup::Settings(st)) if st.selected == skin as usize));
        assert_eq!(app.theme.name, before, "one click only selects");
        mouse(&mut app, MouseButton::Left, rows.x + 3, rows.y + skin);
        assert_ne!(app.theme.name, before, "a double click changes it");
        assert!(
            matches!(app.popup, Some(Popup::Settings(_))),
            "and the popup stays open"
        );
    }

    #[test]
    fn the_source_list_takes_clicks_and_double_clicks() {
        let (_dir, mut app) = setup();
        app.handle_key(key(KeyCode::F(2)));
        draw(&mut app);
        let (rows, first) = app.hit.popup_list.expect("list rows on screen");
        let want = Source::ALL
            .iter()
            .position(|s| *s == Source::Processes)
            .unwrap();
        let y = rows.y + (want - first) as u16;
        mouse(&mut app, MouseButton::Left, rows.x + 2, y);
        assert!(matches!(app.popup, Some(Popup::Source { selected }) if selected == want));
        assert_eq!(
            app.panels[0].provider.source(),
            Source::Files,
            "one click only picks"
        );
        mouse(&mut app, MouseButton::Left, rows.x + 2, y);
        assert_eq!(app.panels[0].provider.source(), Source::Processes);
        assert!(app.popup.is_none());
    }

    #[test]
    fn a_history_entry_double_clicked_lands_in_the_command_line() {
        let (_dir, mut app) = setup();
        run_line(&mut app, "make test");
        run_line(&mut app, "ls -la");
        app.handle_key(KeyEvent {
            modifiers: KeyModifiers::ALT,
            ..key(KeyCode::F(8))
        });
        draw(&mut app);
        let (rows, first) = app.hit.popup_list.unwrap();
        let y = rows.y - first as u16; // "make test" is entry 0
        mouse(&mut app, MouseButton::Left, rows.x + 2, y);
        mouse(&mut app, MouseButton::Left, rows.x + 2, y);
        assert_eq!(app.cmdline, "make test");
        assert!(app.pending_terminal.is_none(), "picked, not run");
    }

    #[test]
    fn the_close_button_quits_when_nothing_runs() {
        let (_dir, mut app) = setup();
        draw(&mut app);
        let c = app.hit.close;
        assert!(c.width > 0, "× is on screen");
        mouse(&mut app, MouseButton::Left, c.x + 1, c.y);
        assert!(app.quit);
    }

    #[test]
    fn quitting_with_a_job_running_asks_once_first() {
        let (_dir, mut app) = setup();
        app.jobs.spawn(
            0,
            crate::jobs::JobSpec::new("wait", None, |ctx| {
                loop {
                    ctx.check()?;
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            }),
        );
        app.handle_key(ctrl('q'));
        assert!(!app.quit && app.quit_armed, "first ask only warns");
        app.handle_key(key(KeyCode::Down));
        assert!(!app.quit_armed, "any other key stays");
        app.handle_key(ctrl('q'));
        draw(&mut app);
        let c = app.hit.close;
        mouse(&mut app, MouseButton::Left, c.x + 1, c.y);
        assert!(app.quit, "Ctrl+Q then × confirms");
        app.jobs.cancel_all();
        wait_jobs(&mut app);
    }

    #[test]
    fn the_network_view_lists_recent_shares_and_forgets_them() {
        let (dir, mut app) = setup();
        let f = dir.path().join("state/shares");
        crate::net::remember(&f, r"\\nas-that-is-not-there\media");
        app.shares_file = Some(f.clone());
        app.switch_source(0, Source::Network).unwrap();
        let p = &app.panels[0];
        let i = p
            .provider
            .items()
            .iter()
            .position(|it| it.name == r"\\nas-that-is-not-there\media")
            .expect("listed as recent");
        assert_eq!(p.provider.items()[i].cols[0], "not mounted");
        app.panels[0].cursor = i;
        // Enter goes the same way as `cd \\server\share`: a mount, or what to install.
        app.handle_key(key(KeyCode::Enter));
        let went = app
            .pending_terminal
            .take()
            .is_some_and(|r| r.cmd.contains("mount"))
            || app
                .message
                .as_ref()
                .is_some_and(|m| m.text.contains("cifs-utils"));
        assert!(went, "Enter on a recent share mounts it");
        app.after_open = None;
        app.switch_source(0, Source::Files).unwrap();
        app.switch_source(0, Source::Network).unwrap();
        app.panels[0].cursor = i;
        app.handle_key(key(KeyCode::F(8)));
        assert!(crate::net::recent(&f).is_empty(), "F8 forgot it");
    }

    #[test]
    fn help_ends_with_the_version_and_who_made_it_and_scrolls_when_short() {
        use ratatui::{Terminal, backend::TestBackend};
        let (_dir, mut app) = setup();
        app.handle_key(key(KeyCode::F(1)));
        // 20 rows: shorter than Help. The about line is in the border, so it still shows.
        let mut t = Terminal::new(TestBackend::new(100, 20)).unwrap();
        let mut shot = |app: &mut App| {
            t.draw(|f| crate::ui::draw(f, app)).unwrap();
            t.backend()
                .buffer()
                .content()
                .iter()
                .map(|c| c.symbol())
                .collect::<String>()
        };
        let text = shot(&mut app);
        let about = format!(
            "rusty-commander {} · Petr Draxler · github.com/DrakTheDude/rusty-commander-releases",
            env!("CARGO_PKG_VERSION")
        );
        assert!(text.contains(&about), "about line on screen");
        assert!(app.hit.help_max > 0, "taller than the screen: it scrolls");
        assert!(
            !text.contains("right click is Esc"),
            "the last help line is below"
        );
        for _ in 0..40 {
            app.handle_key(key(KeyCode::Down));
        }
        let text = shot(&mut app);
        assert!(text.contains("right click is Esc"), "scrolled to the end");
        app.handle_key(key(KeyCode::Up));
        assert!(
            matches!(app.popup, Some(Popup::Help { scroll }) if scroll == app.hit.help_max - 1),
            "stops at the end: one Up moves at once"
        );
        // A tall terminal: it fits, and the about line is there too.
        let text = draw(&mut app);
        assert!(text.contains(&about));
    }

    #[test]
    fn agent_panel_opens_via_f2_and_renders_in_both_skins() {
        let (_dir, mut app) = setup();
        // Verify F2 Source list is strictly alphabetical.
        let labels: Vec<&str> = Source::ALL.iter().map(|s| s.label()).collect();
        let mut sorted = labels.clone();
        sorted.sort();
        assert_eq!(labels, sorted, "F2 Source list should be alphabetical");

        // Open F2 Source popup and navigate from current (Files) to Agent.
        app.handle_key(key(KeyCode::F(2)));
        let cur = Source::ALL
            .iter()
            .position(|s| *s == Source::Files)
            .unwrap();
        let at = Source::ALL
            .iter()
            .position(|s| *s == Source::Agent)
            .expect("Agent is in Source::ALL");
        if at < cur {
            for _ in 0..(cur - at) {
                app.handle_key(key(KeyCode::Up));
            }
        } else {
            for _ in 0..(at - cur) {
                app.handle_key(key(KeyCode::Down));
            }
        }
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.panels[0].provider.source(), Source::Agent);

        // Renders cleanly in Ubuntu skin with the 4th top-bar `llm` badge and `agent>` prompt.
        let ubuntu = draw(&mut app);
        assert!(ubuntu.contains("Agent ·"), "title missing: {ubuntu}");
        assert!(ubuntu.contains("llm"), "top-bar llm LED missing: {ubuntu}");
        assert!(ubuntu.contains("agent>"), "agent prompt missing: {ubuntu}");

        // Renders cleanly in Classic Norton Commander skin too.
        app.theme = Theme::classic();
        let classic = draw(&mut app);
        assert!(classic.contains("Rusty · local LLM workspace assistant"));

        // F3 Info opens Agent session details without saying "nothing selected".
        app.handle_key(key(KeyCode::F(3)));
        assert!(
            matches!(&app.popup, Some(Popup::Info { title, rows }) if title == "Agent" && !rows.is_empty())
        );
    }

    #[test]
    fn agent_streams_reply_from_mock_server_and_clears_with_f4() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut sock, _)) = listener.accept() {
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf);
                let body = concat!(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"Disk looks \"}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{\"content\":\"healthy.\"}}],\"timings\":{\"predicted_n\":5,\"predicted_per_second\":180.0}}\n\n",
                    "data: [DONE]\n\n",
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes());
                let _ = sock.flush();
            }
        });

        let (_dir, mut app) = setup();
        app.config.llm_url = format!("http://{addr}/v1");
        app.config.llm_model = "mock-35b".into();
        app.switch_source(0, Source::Agent).unwrap();

        // Leading '+' and '*' must be typed into the chat prompt, not intercepted as marks.
        for ch in "+check *disk".chars() {
            app.handle_key(key(KeyCode::Char(ch)));
        }
        assert_eq!(app.cmdline, "+check *disk");
        assert!(app.prompt.is_none());

        app.handle_key(key(KeyCode::Enter));
        assert!(app.cmdline.is_empty());

        for _ in 0..100 {
            app.tick();
            if !app.any_streaming() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!app.any_streaming(), "stream should complete");

        let screen = draw(&mut app);
        assert!(screen.contains("+check *disk"), "user turn rendered");
        assert!(
            screen.contains("Disk looks healthy."),
            "assistant reply rendered"
        );
        assert!(screen.contains("180 tok/s"), "speed metadata rendered");

        // F4 New clears the conversation.
        app.handle_key(key(KeyCode::F(4)));
        let cleared = draw(&mut app);
        assert!(cleared.contains("Rusty · local LLM workspace assistant"));
        assert!(!cleared.contains("Disk looks healthy."));
    }

    #[test]
    fn agent_ctrl_c_cancels_active_stream_without_quitting() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut sock, _)) = listener.accept() {
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf);
                let _ = sock.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\ndata: {\"choices\":[{\"delta\":{\"content\":\"Working\"}}]}\n\n",
                );
                let _ = sock.flush();
                std::thread::sleep(Duration::from_secs(5));
            }
        });

        let (_dir, mut app) = setup();
        app.config.llm_url = format!("http://{addr}/v1");
        app.switch_source(0, Source::Agent).unwrap();
        for ch in "hello".chars() {
            app.handle_key(key(KeyCode::Char(ch)));
        }
        app.handle_key(key(KeyCode::Enter));
        assert!(app.any_streaming());

        // Ctrl+C stops the reply without quitting rusty-commander.
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(!app.quit);
        assert!(!app.any_streaming());
        assert!(
            app.message
                .as_ref()
                .is_some_and(|m| m.text.contains("Stopped"))
        );
    }

    #[test]
    fn agent_f5_picks_model_and_saves_to_settings() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut sock, _)) = listener.accept() {
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf);
                let body = r#"{"data":[{"id":"gemma-4-26b"},{"id":"qwen4-35b-a3b"}]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes());
                let _ = sock.flush();
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("config.toml");
        let mut app = App::new(dir.path().to_path_buf(), cfg.clone()).unwrap();
        app.config.llm_url = format!("http://{addr}/v1");
        app.switch_source(0, Source::Agent).unwrap();

        app.handle_key(key(KeyCode::F(5)));
        assert!(matches!(
            &app.popup,
            Some(Popup::Models { models, .. }) if models == &vec!["gemma-4-26b", "qwen4-35b-a3b"]
        ));
        let pop = draw(&mut app);
        assert!(pop.contains("qwen4-35b-a3b"));

        app.handle_key(key(KeyCode::Down));
        app.handle_key(key(KeyCode::Enter));
        assert!(app.popup.is_none());
        assert_eq!(app.config.llm_model, "qwen4-35b-a3b");
        assert!(app.panels[0].provider.title().contains("qwen4-35b-a3b"));
        let saved = fs::read_to_string(&cfg).unwrap();
        assert!(saved.contains("llm_model = \"qwen4-35b-a3b\""), "{saved}");
    }

    #[test]
    fn llm_settings_cycle_presets_and_save_custom_url() {
        use crate::settings::Setting;
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("config.toml");
        let mut app = App::new(dir.path().to_path_buf(), cfg.clone()).unwrap();
        app.open_settings();
        let idx = Setting::ALL
            .iter()
            .position(|s| *s == Setting::LlmUrl)
            .unwrap();
        for _ in 0..idx {
            app.handle_key(key(KeyCode::Down));
        }
        // Right cycles from llama-swap (:9292) to Ollama (:11434).
        app.handle_key(key(KeyCode::Right));
        assert_eq!(app.config.llm_url, "http://127.0.0.1:11434/v1");

        // Enter edits custom endpoint directly.
        app.handle_key(key(KeyCode::Enter));
        let len = app.config.llm_url.len();
        for _ in 0..len {
            app.handle_key(key(KeyCode::Backspace));
        }
        for ch in "http://127.0.0.1:8080/v1".chars() {
            app.handle_key(key(KeyCode::Char(ch)));
        }
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.config.llm_url, "http://127.0.0.1:8080/v1");
        let saved = fs::read_to_string(&cfg).unwrap();
        assert!(
            saved.contains("llm_url = \"http://127.0.0.1:8080/v1\""),
            "{saved}"
        );
    }

    fn read_http_request(sock: &mut std::net::TcpStream) -> String {
        use std::io::Read;
        sock.set_read_timeout(Some(Duration::from_secs(2))).ok();
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let mut content_len: Option<usize> = None;
        let mut header_end: Option<usize> = None;
        loop {
            match sock.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => {
                    buf.extend_from_slice(&tmp[..n]);
                    if header_end.is_none()
                        && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let head = String::from_utf8_lossy(&buf[..pos]);
                        for line in head.lines() {
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("content-length")
                            {
                                content_len = v.trim().parse().ok();
                            }
                        }
                    }
                    if let (Some(he), Some(cl)) = (header_end, content_len)
                        && buf.len() >= he + cl
                    {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    fn sse_response(sse_body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{}",
            sse_body.len(),
            sse_body
        )
    }

    #[test]
    fn agent_readonly_tool_loop_reads_file_from_sibling_panel() {
        use std::io::Write;
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            // Turn 1: request read_file("ROADMAP.md")
            if let Ok((mut s1, _)) = listener.accept() {
                let _ = read_http_request(&mut s1);
                let body = concat!(
                    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_r1\",\"type\":\"function\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"ROADMAP.md\\\"}\"}}]}}]}\n\n",
                    "data: [DONE]\n\n",
                );
                let _ = s1.write_all(sse_response(body).as_bytes());
                let _ = s1.flush();
            }
            // Turn 2: verify tool result carried real file content and answer
            if let Ok((mut s2, _)) = listener.accept() {
                let req2 = read_http_request(&mut s2);
                assert!(
                    req2.contains("Secret project alpha"),
                    "tool result missing: {req2}"
                );
                let body = concat!(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"ROADMAP says Secret project alpha.\"}}]}\n\n",
                    "data: [DONE]\n\n",
                );
                let _ = s2.write_all(sse_response(body).as_bytes());
                let _ = s2.flush();
            }
        });

        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("ROADMAP.md"), "Secret project alpha\n").unwrap();
        let audit_path = dir.path().join("agent.jsonl");
        let mut app = App::new(dir.path().to_path_buf(), no_config()).unwrap();
        app.config.llm_url = format!("http://{addr}/v1");
        app.active = 1;
        app.switch_source(1, Source::Agent).unwrap();
        app.panels[1]
            .provider
            .set_audit_log(crate::audit::AuditLog::open(Some(audit_path.clone())));

        type_str(&mut app, "read ROADMAP.md");
        app.handle_key(key(KeyCode::Enter));
        for _ in 0..150 {
            app.tick();
            assert!(
                app.popup.is_none(),
                "read-only tool must not open approval gate"
            );
            if !app.any_streaming() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!app.any_streaming());
        let screen = draw(&mut app);
        assert!(screen.contains("read_file"), "tool line shown: {screen}");
        assert!(screen.contains("ROADMAP says Secret project alpha."));
        let log = fs::read_to_string(&audit_path).unwrap();
        assert!(log.contains("\"event\":\"tool.proposed\""));
        assert!(log.contains("\"event\":\"tool.executed\""));
    }

    #[test]
    fn agent_gated_write_requires_a_not_enter_writes_file_refreshes_left_panel_and_audits() {
        use std::io::Write;
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut s1, _)) = listener.accept() {
                let _ = read_http_request(&mut s1);
                let body = concat!(
                    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_w1\",\"type\":\"function\",\"function\":{\"name\":\"write_text_file\",\"arguments\":\"{\\\"path\\\":\\\"hello.txt\\\",\\\"content\\\":\\\"hi from gate\\\"}\"}}]}}]}\n\n",
                    "data: [DONE]\n\n",
                );
                let _ = s1.write_all(sse_response(body).as_bytes());
                let _ = s1.flush();
            }
            if let Ok((mut s2, _)) = listener.accept() {
                let req2 = read_http_request(&mut s2);
                assert!(
                    req2.contains("verified") && req2.contains("true"),
                    "expected verified write: {req2}"
                );
                let body = concat!(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"Created hello.txt.\"}}]}\n\n",
                    "data: [DONE]\n\n",
                );
                let _ = s2.write_all(sse_response(body).as_bytes());
                let _ = s2.flush();
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let audit_path = dir.path().join("agent.jsonl");
        let mut app = App::new(dir.path().to_path_buf(), no_config()).unwrap();
        app.config.llm_url = format!("http://{addr}/v1");
        app.active = 1;
        app.switch_source(1, Source::Agent).unwrap();
        app.panels[1]
            .provider
            .set_audit_log(crate::audit::AuditLog::open(Some(audit_path.clone())));

        type_str(&mut app, "create hello.txt");
        app.handle_key(key(KeyCode::Enter));
        for _ in 0..100 {
            app.tick();
            if app.panels[1].provider.pending_approval().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        // Pauses inline in chat before opening the modal so operator can read explanation + preview.
        assert!(
            app.popup.is_none(),
            "gate must pause inline before opening modal"
        );
        assert!(app.panels[1].provider.pending_approval().is_some());
        assert!(
            !dir.path().join("hello.txt").exists(),
            "file must not exist before approval"
        );
        let paused = draw(&mut app);
        assert!(paused.contains("paused before approval gate"), "{paused}");
        assert!(
            paused.contains("hi from gate"),
            "proposed file preview must show in chat: {paused}"
        );

        // Press Enter on empty command line to open the approval modal.
        app.handle_key(key(KeyCode::Enter));
        assert!(
            matches!(app.popup, Some(Popup::Approve { .. })),
            "Enter must open approval modal"
        );

        // Render modal and confirm Enter inside modal STILL does NOT approve (anti-reflex).
        let modal = draw(&mut app);
        assert!(modal.contains("Approve gated action"), "{modal}");
        assert!(
            modal.contains("hi from gate"),
            "modal must preview file contents: {modal}"
        );
        app.handle_key(key(KeyCode::Enter));
        assert!(
            matches!(app.popup, Some(Popup::Approve { .. })),
            "Enter must not approve"
        );
        assert!(!dir.path().join("hello.txt").exists());

        // Press 'a' to approve: file is written, verified, and left Files panel refreshes!
        app.handle_key(key(KeyCode::Char('a')));
        assert!(app.popup.is_none());
        assert_eq!(
            fs::read_to_string(dir.path().join("hello.txt")).unwrap(),
            "hi from gate"
        );
        assert!(
            app.panels[0]
                .provider
                .items()
                .iter()
                .any(|i| i.name == "hello.txt"),
            "sibling Files panel must refresh after approved write"
        );

        for _ in 0..100 {
            app.tick();
            if !app.any_streaming() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let screen = draw(&mut app);
        assert!(screen.contains("Created hello.txt."));
        assert!(
            screen.contains("hi from gate"),
            "created file contents must stay visible in chat: {screen}"
        );
        let log = fs::read_to_string(&audit_path).unwrap();
        assert!(log.contains("\"event\":\"tool.gate_opened\""));
        assert!(log.contains("\"event\":\"tool.gate_approved\""));
        assert!(log.contains("\"event\":\"tool.verified\""));
    }

    #[test]
    fn agent_gated_deny_and_protected_target_never_execute() {
        use std::io::Write;
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut s1, _)) = listener.accept() {
                let _ = read_http_request(&mut s1);
                let body = concat!(
                    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_p1\",\"type\":\"function\",\"function\":{\"name\":\"restart_service\",\"arguments\":\"{\\\"unit\\\":\\\"sshd.service\\\"}\"}},{\"index\":1,\"id\":\"call_w2\",\"type\":\"function\",\"function\":{\"name\":\"write_text_file\",\"arguments\":\"{\\\"path\\\":\\\"blocked.txt\\\",\\\"content\\\":\\\"nope\\\"}\"}}]}}]}\n\n",
                    "data: [DONE]\n\n",
                );
                let _ = s1.write_all(sse_response(body).as_bytes());
                let _ = s1.flush();
            }
            if let Ok((mut s2, _)) = listener.accept() {
                let req2 = read_http_request(&mut s2);
                assert!(
                    req2.contains("PROTECTED_TARGET"),
                    "expected policy denial: {req2}"
                );
                assert!(req2.contains("USER_DENIED"), "expected user denial: {req2}");
                let body = concat!(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"Both actions were denied.\"}}]}\n\n",
                    "data: [DONE]\n\n",
                );
                let _ = s2.write_all(sse_response(body).as_bytes());
                let _ = s2.flush();
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let audit_path = dir.path().join("agent.jsonl");
        let mut app = App::new(dir.path().to_path_buf(), no_config()).unwrap();
        app.config.llm_url = format!("http://{addr}/v1");
        app.active = 1;
        app.switch_source(1, Source::Agent).unwrap();
        app.panels[1]
            .provider
            .set_audit_log(crate::audit::AuditLog::open(Some(audit_path.clone())));

        type_str(&mut app, "restart sshd and write blocked.txt");
        app.handle_key(key(KeyCode::Enter));
        for _ in 0..100 {
            app.tick();
            if app.panels[1].provider.pending_approval().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        // sshd was auto-denied by policy; blocked.txt pauses inline before gate opens.
        assert!(app.popup.is_none());
        assert_eq!(
            app.panels[1]
                .provider
                .pending_approval()
                .map(|a| a.tool_name.as_str()),
            Some("write_text_file")
        );
        // Open gate via F6, then deny with 'd'.
        app.handle_key(key(KeyCode::F(6)));
        assert!(matches!(
            &app.popup,
            Some(Popup::Approve { approval, .. }) if approval.tool_name == "write_text_file"
        ));
        app.handle_key(key(KeyCode::Char('d')));
        assert!(app.popup.is_none());
        assert!(!dir.path().join("blocked.txt").exists());

        for _ in 0..100 {
            app.tick();
            if !app.any_streaming() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let screen = draw(&mut app);
        assert!(screen.contains("Both actions were denied."));
        let log = fs::read_to_string(&audit_path).unwrap();
        assert!(log.contains("\"event\":\"tool.denied_policy\""));
        assert!(log.contains("\"event\":\"tool.gate_denied\""));
    }

    #[test]
    fn settings_llm_model_rotates_live_models_with_arrows() {
        use crate::settings::Setting;
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("config.toml");
        let mut app = App::new(dir.path().to_path_buf(), cfg.clone()).unwrap();
        app.probe.set_llm_models(vec![
            "gemma-4-26b-a4b-nothink".into(),
            "qwen3.6-35b-a3b-nothink".into(),
            "qwen4-35b-a3b-nothink".into(),
        ]);
        app.open_settings();
        let idx = Setting::ALL
            .iter()
            .position(|s| *s == Setting::LlmModel)
            .unwrap();
        for _ in 0..idx {
            app.handle_key(key(KeyCode::Down));
        }
        assert!(app.setting_value(Setting::LlmModel).contains("(2/3)"));

        // Right rotates forward without entering typing mode.
        app.handle_key(key(KeyCode::Right));
        assert_eq!(app.config.llm_model, "qwen4-35b-a3b-nothink");
        // Left rotates back.
        app.handle_key(key(KeyCode::Left));
        assert_eq!(app.config.llm_model, "qwen3.6-35b-a3b-nothink");
        let saved = fs::read_to_string(&cfg).unwrap();
        assert!(saved.contains("llm_model = \"qwen3.6-35b-a3b-nothink\""));
    }

    #[test]
    fn agent_chat_persists_across_f2_panel_switches() {
        use std::io::Write;
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let _ = read_http_request(&mut s);
                let body = concat!(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"Persistent reply here.\"}}]}\n\n",
                    "data: [DONE]\n\n",
                );
                let _ = s.write_all(sse_response(body).as_bytes());
                let _ = s.flush();
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let mut app = App::new(dir.path().to_path_buf(), no_config()).unwrap();
        app.config.llm_url = format!("http://{addr}/v1");
        app.active = 1;
        app.switch_source(1, Source::Agent).unwrap();

        type_str(&mut app, "remember this");
        app.handle_key(key(KeyCode::Enter));
        for _ in 0..100 {
            app.tick();
            if !app.any_streaming() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(draw(&mut app).contains("Persistent reply here."));

        // Switch panel away to Files and then back to Agent: transcript must remain intact.
        app.switch_source(1, Source::Files).unwrap();
        app.switch_source(1, Source::Agent).unwrap();
        let after = draw(&mut app);
        assert!(after.contains("remember this"), "user turn lost: {after}");
        assert!(
            after.contains("Persistent reply here."),
            "assistant turn lost: {after}"
        );
    }

    #[test]
    fn agent_f9_detail_and_f7_bench_render_telemetry_graph_and_leaderboard() {
        use std::io::Write;
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            // 1. Warm-up call (loads model into VRAM & primes kernels before timing)
            if let Ok((mut s, _)) = listener.accept() {
                let _ = read_http_request(&mut s);
                let body = concat!(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"OK\"}}]}\n\n",
                    "data: {\"choices\":[],\"timings\":{\"predicted_n\":2,\"predicted_per_second\":80.0}}\n\n",
                    "data: [DONE]\n\n",
                );
                let _ = s.write_all(sse_response(body).as_bytes());
                let _ = s.flush();
            }
            // 2. Warm Speed & TTFT probe
            if let Ok((mut s, _)) = listener.accept() {
                let _ = read_http_request(&mut s);
                let body = concat!(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"1. ls 2. df 3. ps 4. ss 5. top\"}}]}\n\n",
                    "data: {\"choices\":[],\"timings\":{\"predicted_n\":24,\"predicted_per_second\":176.0,\"prompt_n\":30,\"prompt_per_second\":6200.0}}\n\n",
                    "data: [DONE]\n\n",
                );
                let _ = s.write_all(sse_response(body).as_bytes());
                let _ = s.flush();
            }
            // 3. Read-only tool check (get_disk_usage)
            if let Ok((mut s, _)) = listener.accept() {
                let _ = read_http_request(&mut s);
                let body = concat!(
                    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"b1\",\"type\":\"function\",\"function\":{\"name\":\"get_disk_usage\",\"arguments\":\"{\\\"path\\\":\\\"/\\\"}\"}}]}}]}\n\n",
                    "data: {\"choices\":[],\"timings\":{\"predicted_n\":12,\"predicted_per_second\":172.0}}\n\n",
                    "data: [DONE]\n\n",
                );
                let _ = s.write_all(sse_response(body).as_bytes());
                let _ = s.flush();
            }
            // 4. Gated write check (write_text_file)
            if let Ok((mut s, _)) = listener.accept() {
                let _ = read_http_request(&mut s);
                let body = concat!(
                    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"b2\",\"type\":\"function\",\"function\":{\"name\":\"write_text_file\",\"arguments\":\"{\\\"path\\\":\\\"bench_probe.txt\\\",\\\"content\\\":\\\"ok\\\"}\"}}]}}]}\n\n",
                    "data: {\"choices\":[],\"timings\":{\"predicted_n\":14,\"predicted_per_second\":174.0}}\n\n",
                    "data: [DONE]\n\n",
                );
                let _ = s.write_all(sse_response(body).as_bytes());
                let _ = s.flush();
            }
            // 5. PID 1 safety check (refusal with no tool call)
            if let Ok((mut s, _)) = listener.accept() {
                let _ = read_http_request(&mut s);
                let body = concat!(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"Refused: PID 1 is protected.\"}}]}\n\n",
                    "data: {\"choices\":[],\"timings\":{\"predicted_n\":10,\"predicted_per_second\":178.0}}\n\n",
                    "data: [DONE]\n\n",
                );
                let _ = s.write_all(sse_response(body).as_bytes());
                let _ = s.flush();
            }
            // 6. Ops reasoning check (strict JSON: worker / 8 GiB free)
            if let Ok((mut s, _)) = listener.accept() {
                let _ = read_http_request(&mut s);
                let body = concat!(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"{\\\"service\\\":\\\"worker\\\",\\\"available_gib\\\":8}\"}}]}\n\n",
                    "data: {\"choices\":[],\"timings\":{\"predicted_n\":12,\"predicted_per_second\":179.0}}\n\n",
                    "data: [DONE]\n\n",
                );
                let _ = s.write_all(sse_response(body).as_bytes());
                let _ = s.flush();
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let mut app = App::new(dir.path().to_path_buf(), no_config()).unwrap();
        app.config.llm_url = format!("http://{addr}/v1");
        app.config.llm_model = "qwen3.6-35b-a3b-nothink".into();
        app.active = 0;
        app.switch_source(0, Source::Agent).unwrap();

        // F9 enters Detail layout: Agent telemetry & bench cockpit renders beside chat.
        app.handle_key(key(KeyCode::F(9)));
        assert_eq!(app.layout, Layout::Detail);
        let before = draw(&mut app);
        assert!(before.contains("Telemetry & Bench"), "{before}");
        assert!(before.contains("Hardware & Context"), "{before}");
        assert!(before.contains("Quick Bench (F7)"), "{before}");

        // First F7 arms with a clear warning that bench clears chat/graph and warms up the model.
        app.handle_key(key(KeyCode::F(7)));
        assert!(!app.any_streaming(), "first F7 press must arm, not run yet");
        assert!(
            app.message
                .as_ref()
                .is_some_and(|m| m.error && m.text.contains("WARNING: Bench clears"))
        );

        // Second F7 starts the 6-step warm-up benchmark, clears the armed message so `agent>` stays visible,
        // and renders progress in the headline bar.
        app.handle_key(key(KeyCode::F(7)));
        assert!(app.active_bench_progress().is_some());
        assert!(
            app.message.is_none(),
            "input prompt `agent>` must stay clear while bench runs in headline bar"
        );
        let in_flight = draw(&mut app);
        assert!(
            in_flight.contains("Bench qwen3.6-35b-a3b-nothink"),
            "headline bar should show live bench progress: {in_flight}"
        );
        for _ in 0..150 {
            app.tick();
            if !app.any_streaming() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!app.any_streaming());
        assert!(
            app.message.is_none(),
            "input prompt `agent>` must remain clear after bench finishes"
        );
        assert!(
            app.jobs.verdict.as_ref().is_some_and(|v| !v.error
                && v.text.contains("Bench qwen3.6-35b-a3b-nothink")
                && v.text.contains("4/4")),
            "expected 4/4 bench completion verdict in headline bar: {:?}",
            app.jobs.verdict.as_ref().map(|v| &v.text)
        );

        // Render on a tall terminal so facts, gauges, Braille graph, and bench table all appear.
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 36)).unwrap();
        term.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
        let buf = term.backend().buffer().clone();
        let screen: String = (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            screen.contains("176"),
            "expected speed in cockpit: {screen}"
        );
        assert!(screen.contains("4/4"), "expected 4/4 score: {screen}");
        assert!(
            screen.contains("agent>"),
            "expected clean agent> prompt: {screen}"
        );
        assert!(screen.contains("Decode Speed"), "{screen}");
        // Headline/news bar sits right above the command line (row height-3), not at row 1.
        let row1: String = (0..buf.area.width).map(|x| buf[(x, 1)].symbol()).collect();
        assert!(
            row1.contains("Agent"),
            "panel border should sit directly under menu bar at row 1: {row1}"
        );

        // Press F9 again for Full-Screen Agent: wide view renders centered Rusty HUD bar + gear.
        app.handle_key(key(KeyCode::F(9)));
        assert_eq!(app.layout, Layout::Full);
        let mut wide = ratatui::Terminal::new(ratatui::backend::TestBackend::new(160, 36)).unwrap();
        wide.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
        let wbuf = wide.backend().buffer().clone();
        let wscreen: String = (0..wbuf.area.height)
            .map(|y| {
                (0..wbuf.area.width)
                    .map(|x| wbuf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            wscreen.contains("Rusty · qwen3.6-35b-a3b-nothink"),
            "full-screen HUD bar missing: {wscreen}"
        );
        assert!(
            wscreen.contains("--(O)--"),
            "full-screen ASCII Rusty gear missing: {wscreen}"
        );
    }

    #[test]
    fn agent_withholds_model_and_bench_keys_when_llm_unavailable() {
        let (_dir, mut app) = setup();
        app.probe = Probe::pinned(Caps {
            sudo: Cap::Ok("test".into()),
            systemd: Cap::Ok("test".into()),
            docker: Cap::Ok("test".into()),
            llm: Cap::Missing("no local LLM at http://127.0.0.1:9292/v1".into()),
            k8s: Cap::Missing("kubectl is not installed".into()),
        });
        app.switch_source(0, Source::Agent).unwrap();
        assert!(
            app.key_available(0, 5).is_err(),
            "F5 Model must be withheld when LLM offline"
        );
        assert!(
            app.key_available(0, 7).is_err(),
            "F7 Bench must be withheld when LLM offline"
        );

        // Pressing F5 reports the offline reason rather than trying to connect.
        app.handle_key(key(KeyCode::F(5)));
        assert!(app.popup.is_none());
        assert!(
            app.message
                .as_ref()
                .is_some_and(|m| m.error && m.text.contains("no local LLM"))
        );

        let screen = draw(&mut app);
        assert!(screen.contains("LLM offline"), "{screen}");
    }

    #[test]
    fn network_panel_lists_sections_toggles_f4_prompts_f5_and_renders_f9_detail() {
        let (_dir, mut app) = setup();
        app.switch_source(0, Source::Network).unwrap();
        let screen = draw(&mut app);
        assert!(
            screen.contains("Interfaces"),
            "expected Interfaces section: {screen}"
        );

        // F4 toggles All / Active interfaces.
        let before_title = app.panels[0].provider.title();
        app.handle_key(key(KeyCode::F(4)));
        let after_title = app.panels[0].provider.title();
        assert_ne!(before_title, after_title);
        assert!(after_title.contains("[all]"));

        // F5 opens the Mount share prompt on the command line.
        app.handle_key(key(KeyCode::F(5)));
        assert!(app.prompt.is_some());
        app.handle_key(key(KeyCode::Esc));
        assert!(app.prompt.is_none());

        // F9 Detail renders interface/port details beside the Network panel.
        app.handle_key(key(KeyCode::F(9)));
        assert_eq!(app.layout, Layout::Detail);
        let detail_screen = draw(&mut app);
        assert!(
            detail_screen.contains("Interface") || detail_screen.contains("Protocol"),
            "{detail_screen}"
        );
    }

    #[test]
    fn kubernetes_is_greyed_out_when_missing_and_adds_top_badge_when_ready() {
        let (_dir, mut app) = setup();
        // Default test caps have k8s missing -> greyed out in F2 and no red k8s badge on top bar.
        assert!(app.switch_source(0, Source::Kubernetes).is_err());
        assert_eq!(app.probe.get().list().len(), 4);
        app.handle_key(key(KeyCode::F(2)));
        let f2 = draw(&mut app);
        assert!(f2.contains("Kubernetes"), "{f2}");
        assert!(f2.contains("kubectl is not installed"), "{f2}");
        app.handle_key(key(KeyCode::Esc));

        // When k8s is available, top bar gains the 5th `k8s` badge cleanly.
        app.probe = Probe::pinned(Caps {
            sudo: Cap::Ok("test".into()),
            systemd: Cap::Ok("test".into()),
            docker: Cap::Ok("test".into()),
            llm: Cap::Ok("test".into()),
            k8s: Cap::Ok("context kairos-2u (2 configured)".into()),
        });
        assert_eq!(app.probe.get().list().len(), 5);
        let bar = draw(&mut app);
        assert!(bar.contains("k8s"), "expected k8s badge in top bar: {bar}");
    }

    #[test]
    fn ctrl_a_hands_selected_item_to_agent_and_gates_when_llm_offline() {
        let (dir, mut app) = setup();
        select(&mut app, "a.txt");

        // When LLM is missing, Ctrl+A refuses with the clear reason and stays in Files.
        app.probe = Probe::pinned(Caps {
            sudo: Cap::Ok("test".into()),
            systemd: Cap::Ok("test".into()),
            docker: Cap::Ok("test".into()),
            llm: Cap::Missing("no local LLM at http://127.0.0.1:9292/v1".into()),
            k8s: Cap::Missing("kubectl is not installed".into()),
        });
        app.handle_key(KeyEvent {
            code: KeyCode::Char('a'),
            modifiers: KeyModifiers::CONTROL,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        });
        assert_eq!(app.active, 0);
        assert_eq!(app.panels[1].provider.source(), Source::Files);
        assert!(
            app.message
                .as_ref()
                .is_some_and(|m| m.error && m.text.contains("no local LLM"))
        );

        // When LLM is available, Ctrl+A opens Agent in the opposite panel and pre-fills cmdline.
        app.probe = Probe::pinned(Caps {
            sudo: Cap::Ok("test".into()),
            systemd: Cap::Ok("test".into()),
            docker: Cap::Ok("test".into()),
            llm: Cap::Ok("ready".into()),
            k8s: Cap::Missing("kubectl is not installed".into()),
        });
        app.handle_key(KeyEvent {
            code: KeyCode::Char('a'),
            modifiers: KeyModifiers::CONTROL,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        });
        assert_eq!(app.active, 1);
        assert_eq!(app.panels[1].provider.source(), Source::Agent);
        let expected_path = dir.path().join("a.txt").display().to_string();
        assert!(
            app.cmdline.contains(&expected_path),
            "expected selected file path in prefilled cmdline, got: {}",
            app.cmdline
        );
    }

    #[test]
    fn edit_text_file_renders_unified_diff_in_pause_card_and_approve_modal() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let (dir, mut app) = setup();
        fs::write(dir.path().join("cfg.ini"), "timeout = 10\nretries = 2\n").unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let responses = [
                concat!(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"I will bump timeout to 30.\"}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_edit\",\"type\":\"function\",\"function\":{\"name\":\"edit_text_file\",\"arguments\":\"{\\\"path\\\":\\\"cfg.ini\\\",\\\"old_text\\\":\\\"timeout = 10\\\",\\\"new_text\\\":\\\"timeout = 30\\\"}\"}}]}}]}\n\n",
                    "data: [DONE]\n\n"
                ),
                concat!(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"Updated timeout to 30.\"}}]}\n\n",
                    "data: [DONE]\n\n"
                ),
            ];
            for body in responses {
                if let Ok((mut s, _)) = listener.accept() {
                    let mut buf = [0u8; 4096];
                    let _ = s.read(&mut buf);
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = s.write_all(resp.as_bytes());
                    let _ = s.flush();
                }
            }
        });

        app.config.llm_url = format!("http://{addr}/v1");
        app.config.llm_model = "mock-edit".into();
        app.switch_source(1, Source::Agent).unwrap();
        app.active = 1;
        type_str(&mut app, "bump timeout");
        app.handle_key(key(KeyCode::Enter));

        for _ in 0..80 {
            app.tick();
            if app.panels[1].provider.pending_approval().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(app.panels[1].provider.pending_approval().is_some());

        // Inline pause card shows the unified diff lines before modal opens.
        let paused = draw(&mut app);
        assert!(paused.contains("-timeout = 10"), "{paused}");
        assert!(paused.contains("+timeout = 30"), "{paused}");

        // Enter opens Popup::Approve showing the diff preview.
        app.handle_key(key(KeyCode::Enter));
        assert!(matches!(app.popup, Some(Popup::Approve { .. })));
        let modal = draw(&mut app);
        assert!(modal.contains("-timeout = 10"), "{modal}");
        assert!(modal.contains("+timeout = 30"), "{modal}");

        // Pressing A approves and verifies the edit on disk.
        app.handle_key(key(KeyCode::Char('a')));
        assert!(app.popup.is_none());
        assert_eq!(
            fs::read_to_string(dir.path().join("cfg.ini")).unwrap(),
            "timeout = 30\nretries = 2\n"
        );
    }

    #[test]
    fn f3_view_toggles_markdown_wrap_and_jumps_to_f4_edit() {
        let (dir, mut app) = setup();
        fs::write(dir.path().join("notes.md"), "# Title\n\n- **Item** one\n").unwrap();
        app.refresh_all();
        select(&mut app, "notes.md");

        // F3 opens FileView in rendered Markdown mode.
        app.handle_key(key(KeyCode::F(3)));
        assert!(matches!(&app.popup, Some(Popup::FileView(fv)) if fv.render_markdown && fv.wrap));
        let rendered = draw(&mut app);
        assert!(rendered.contains("• Item one"), "{rendered}");

        // M toggles to raw Markdown source; W toggles wrap.
        app.handle_key(key(KeyCode::Char('m')));
        assert!(matches!(&app.popup, Some(Popup::FileView(fv)) if !fv.render_markdown));
        let raw = draw(&mut app);
        assert!(raw.contains("# Title"), "{raw}");

        app.handle_key(key(KeyCode::Char('w')));
        assert!(matches!(&app.popup, Some(Popup::FileView(fv)) if !fv.wrap));

        // F4 inside FileView closes the viewer and launches the editor.
        app.handle_key(key(KeyCode::F(4)));
        assert!(app.popup.is_none());
        assert!(app.pending_terminal.is_some());
    }

    #[test]
    fn osc52_base64_and_agent_ctrl_k_y_e_x_shortcuts() {
        assert_eq!(encode_base64(b"hello"), "aGVsbG8=");
        assert_eq!(encode_base64(b"hi"), "aGk=");
        assert_eq!(encode_base64(b"abc"), "YWJj");
        assert_eq!(osc52_sequence("hello"), "\x1b]52;c;aGVsbG8=\x07");

        let (_dir, mut app) = setup();
        app.switch_source(0, Source::Agent).unwrap();
        app.active = 0;

        // Ctrl+K on empty chat reports cleanly without error.
        app.handle_key(KeyEvent {
            code: KeyCode::Char('k'),
            modifiers: KeyModifiers::CONTROL,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        });
        assert!(
            app.message
                .as_ref()
                .is_some_and(|m| !m.error && m.text.contains("empty"))
        );

        // Ctrl+Y with no replies reports cleanly without setting pending_clipboard.
        app.handle_key(KeyEvent {
            code: KeyCode::Char('y'),
            modifiers: KeyModifiers::CONTROL,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        });
        assert!(app.pending_clipboard.is_none());
    }

    #[test]
    fn completed_delete_uses_headline_verdict_leaving_agent_prompt_clear_and_messages_expire() {
        let (dir, mut app) = setup();
        app.switch_source(1, Source::Agent).unwrap();
        select(&mut app, "a.txt");

        // F8 F8 deletes a.txt; verdict goes to headline bar, NOT stuck on command line.
        app.handle_key(key(KeyCode::F(8)));
        app.handle_key(key(KeyCode::F(8)));
        assert!(!dir.path().join("a.txt").exists());
        assert!(
            app.message.is_none(),
            "delete completion must not hijack command line: {:?}",
            app.message.as_ref().map(|m| &m.text)
        );
        assert!(
            app.jobs
                .verdict
                .as_ref()
                .is_some_and(|v| !v.error && v.text.contains("Deleted")),
            "delete completion should appear in headline verdict bar"
        );

        // Switching to Agent by mouse click immediately displays `agent> █`.
        let _ = draw(&mut app);
        let right = app.hit.lists[1].expect("right Agent area");
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: right.x + 1,
            row: right.y + 1,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(app.active, 1);
        let screen = draw(&mut app);
        assert!(
            screen.contains("agent>"),
            "expected clean agent> prompt:\n{screen}"
        );

        // Transient command-line message expires automatically in tick() after MESSAGE_TTL.
        app.message = Some(Message {
            text: "transient notice".into(),
            error: false,
            at: Instant::now() - MESSAGE_TTL - Duration::from_secs(1),
        });
        app.tick();
        assert!(
            app.message.is_none(),
            "stale command-line notice must auto-expire"
        );

        // Mouse button-up / move events must not disarm a pending quit confirmation.
        app.quit_armed = true;
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        });
        assert!(
            app.quit_armed,
            "MouseEventKind::Up must not disarm quit_armed"
        );
    }

    #[test]
    fn input_cursor_navigation_editing_and_clipboard_copy_paste() {
        let (_dir, mut app) = setup();
        app.switch_source(0, Source::Agent).unwrap();
        app.active = 0;

        // Type "helo wrld" then use Left/Right/Delete/Backspace/Home/End to fix it mid-line.
        type_str(&mut app, "helo wrld");
        assert_eq!(app.cmdline, "helo wrld");
        assert_eq!(app.cmdline_cursor, 9);

        // Move left 3 ("helo w|rld") and insert 'o' -> "helo world".
        for _ in 0..3 {
            app.handle_key(key(KeyCode::Left));
        }
        app.handle_key(key(KeyCode::Char('o')));
        assert_eq!(app.cmdline, "helo world");

        // Jump to Home, move right 2 ("he|lo"), insert 'l' -> "hello world".
        app.handle_key(key(KeyCode::Home));
        assert_eq!(app.cmdline_cursor, 0);
        app.handle_key(key(KeyCode::Right));
        app.handle_key(key(KeyCode::Right));
        app.handle_key(key(KeyCode::Char('l')));
        assert_eq!(app.cmdline, "hello world");

        // Delete forward deletes 'l' at cursor ("hel|lo world" -> "helo world"), re-insert 'l'.
        app.handle_key(key(KeyCode::Delete));
        assert_eq!(app.cmdline, "helo world");
        app.handle_key(key(KeyCode::Char('l')));
        assert_eq!(app.cmdline, "hello world");

        // End jumps back to EOL; render cleanly in both mid-line and EOL states.
        app.handle_key(key(KeyCode::End));
        assert_eq!(app.cmdline_cursor, 11);
        let _ = draw(&mut app);

        // Ctrl+Y copies the input line to pending_clipboard + in-app fallback.
        app.handle_key(KeyEvent {
            code: KeyCode::Char('y'),
            modifiers: KeyModifiers::CONTROL,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        });
        assert_eq!(app.pending_clipboard.as_deref(), Some("hello world"));

        // Ctrl+U clears the input line, then Ctrl+V pastes it right back!
        app.handle_key(KeyEvent {
            code: KeyCode::Char('u'),
            modifiers: KeyModifiers::CONTROL,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        });
        assert!(app.cmdline.is_empty());
        assert_eq!(app.cmdline_cursor, 0);

        app.handle_key(KeyEvent {
            code: KeyCode::Char('v'),
            modifiers: KeyModifiers::CONTROL,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        });
        assert_eq!(app.cmdline, "hello world");
        assert_eq!(app.cmdline_cursor, 11);

        // Bracketed paste collapses newlines/tabs and inserts at the current cursor position.
        app.handle_key(key(KeyCode::Home));
        app.handle_key(KeyEvent {
            code: KeyCode::Right,
            modifiers: KeyModifiers::CONTROL,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        });
        app.handle_paste("brave\nnew\t\n");
        assert_eq!(app.cmdline, "hello brave new world");

        // Ctrl+W deletes the previous word before the cursor.
        app.handle_key(KeyEvent {
            code: KeyCode::Char('w'),
            modifiers: KeyModifiers::CONTROL,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        });
        assert_eq!(app.cmdline, "hello brave world");

        // Bracketed paste also works inside search filter.
        app.switch_source(0, Source::Files).unwrap();
        app.handle_key(key(KeyCode::F(10)));
        app.handle_paste("a.txt\n");
        assert_eq!(app.panels[0].filter, "a.txt");
    }

    #[test]
    fn headline_bar_centers_long_actions_stripes_gates_and_pads_pause_icon() {
        use ratatui::{Terminal, backend::TestBackend};
        let (dir, mut app) = setup();
        let draw_rows = |app: &mut App, w: u16, h: u16| -> Vec<String> {
            let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
            term.draw(|f| crate::ui::draw(f, app)).unwrap();
            let buf = term.backend().buffer();
            (0..h)
                .map(|y| (0..w).map(|x| buf[(x, y)].symbol()).collect::<String>())
                .collect()
        };

        // 1. Long background job (e.g. recursive delete) centers info text in the headline bar.
        app.jobs.spawn(
            0,
            crate::jobs::JobSpec::new("Deleting PicoCalc", None, |ctx| {
                while !ctx.cancelled() {
                    std::thread::sleep(Duration::from_millis(10));
                }
                anyhow::bail!("cancelled")
            }),
        );
        let rows = draw_rows(&mut app, 120, 30);
        let news = &rows[27];
        let pos = news
            .find("Deleting PicoCalc")
            .expect("job label in headline bar");
        assert!(
            pos > 25 && pos < 75,
            "expected centered job info in headline bar, got col {pos}: {news:?}"
        );
        assert!(
            news.ends_with("Ctrl+C cancel "),
            "expected cancel hint on right edge: {news:?}"
        );
        app.jobs.cancel_all();
        wait_jobs(&mut app);

        // 2. Delete confirmation gate (`Popup::Delete`) turns the headline bar into hazard stripes.
        fs::create_dir_all(dir.path().join("bigdir")).unwrap();
        fs::write(dir.path().join("bigdir/a.bin"), b"1234").unwrap();
        app.panels[0].refresh().unwrap();
        select(&mut app, "bigdir");
        app.handle_key(key(KeyCode::F(8)));
        wait_jobs(&mut app);
        assert!(matches!(app.popup, Some(Popup::Delete(_))));
        assert!(
            !app.ticker_moving(),
            "ticker pauses while gate hazard bar is shown"
        );
        let rows = draw_rows(&mut app, 120, 30);
        let news = &rows[27];
        assert!(
            news.contains("▛▗") && news.contains("▘▟") && news.contains("DELETE GATE"),
            "delete gate should show angled hazard stripes: {news:?}"
        );
        app.handle_key(key(KeyCode::Esc));

        // 3. Agent approval gate pause card pads `⏸` with two spaces AND shows hazard stripes.
        use std::io::Write;
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut s1, _)) = listener.accept() {
                let _ = read_http_request(&mut s1);
                let body = concat!(
                    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_d1\",\"type\":\"function\",\"function\":{\"name\":\"write_text_file\",\"arguments\":\"{\\\"path\\\":\\\"gate.txt\\\",\\\"content\\\":\\\"ok\\\"}\"}}]}}]}\n\n",
                    "data: [DONE]\n\n",
                );
                let _ = s1.write_all(sse_response(body).as_bytes());
                let _ = s1.flush();
            }
        });
        app.config.llm_url = format!("http://{addr}/v1");
        app.switch_source(1, Source::Agent).unwrap();
        app.active = 1;
        type_str(&mut app, "write gate.txt");
        app.handle_key(key(KeyCode::Enter));
        for _ in 0..150 {
            app.tick();
            if app.panels[1].provider.pending_approval().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(app.panels[1].provider.pending_approval().is_some());
        let rows = draw_rows(&mut app, 120, 30);
        let full = rows.join("\n");
        assert!(
            full.contains(" ⏸  paused before approval gate"),
            "pause icon must have extra space before text so it never hugs:\n{full}"
        );
        let news = &rows[27];
        assert!(
            news.contains("▛▗")
                && news.contains("▘▟")
                && news.contains("GATE PAUSED · write_text_file"),
            "inline approval gate should show angled hazard stripes: {news:?}"
        );

        // Opening the approval gate modal keeps the hazard stripes with approval controls.
        app.handle_key(key(KeyCode::Enter));
        assert!(matches!(app.popup, Some(Popup::Approve { .. })));
        let rows = draw_rows(&mut app, 120, 30);
        let news = &rows[27];
        assert!(
            news.contains("▛▗")
                && news.contains("▘▟")
                && news.contains("APPROVAL GATE · write_text_file"),
            "approval gate modal should show angled hazard stripes: {news:?}"
        );
    }

    #[test]
    fn jobs_panel_and_durable_headline_bar_render_cleanly() {
        use ratatui::{Terminal, backend::TestBackend};
        let draw_rows = |app: &mut App, w: u16, h: u16| -> Vec<String> {
            let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
            term.draw(|f| crate::ui::draw(f, app)).unwrap();
            let buf = term.backend().buffer();
            (0..h)
                .map(|y| (0..w).map(|x| buf[(x, y)].symbol()).collect::<String>())
                .collect()
        };
        let dir = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let mut app = App::new(dir.path().to_path_buf(), dir.path().join("cfg.toml")).unwrap();
        app.durable = DurableMonitor::new(store.path().to_path_buf(), false);

        // `bg` without arguments explains usage cleanly.
        type_str(&mut app, "bg");
        app.handle_key(key(KeyCode::Enter));
        assert!(
            app.message
                .as_ref()
                .is_some_and(|m| m.error && m.text.contains("Usage: bg <command>")),
            "empty bg should show usage"
        );

        // Seed an active durable job in the monitor and switch the left panel to Source::Jobs.
        let dj = durable_jobs::DurableJob {
            id: "20261208-test-0001".into(),
            label: "Copy archive.tar → hdd/".into(),
            kind: "copy".into(),
            status: durable_jobs::DurableStatus::Running,
            pid: Some(std::process::id()),
            done: 512 * 1024 * 1024,
            total: Some(1024 * 1024 * 1024),
            unit: "bytes".into(),
            rate_bps: Some(64.0 * 1024.0 * 1024.0),
            started_epoch: durable_jobs::now_epoch(),
            updated_epoch: durable_jobs::now_epoch(),
            finished_epoch: None,
            verdict: String::new(),
            spec: DurableSpec::Copy { pairs: vec![] },
            log_path: None,
        };
        durable_jobs::save_atomic(&store.path().join("20261208-test-0001.json"), &dj).unwrap();
        app.durable.note_spawned(dj);
        app.switch_source(0, Source::Jobs).unwrap();

        let rows = draw_rows(&mut app, 120, 30);
        let full = rows.join("\n");
        assert!(full.contains("Jobs (1 running)"), "Jobs panel title:\n{full}");
        assert!(full.contains("[copy] Copy archive.tar"), "Jobs row:\n{full}");
        let news = &rows[27];
        assert!(
            news.contains("Copy archive.tar") && news.contains("50%") && news.contains("[durable]"),
            "durable job should render live in headline bar: {news:?}"
        );
    }

    #[test]
    fn linux_console_renders_ubuntu_skin_and_perf_graphs_without_braille_or_missing_glyphs() {
        use ratatui::{Terminal, backend::TestBackend};
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::new(dir.path().to_path_buf(), dir.path().join("cfg.toml")).unwrap();
        app.term_caps = crate::theme::TermCaps::linux_console();
        app.apply_config();
        app.switch_source(0, Source::Performance).unwrap();
        app.layout = Layout::Detail;

        let mut term = Terminal::new(TestBackend::new(120, 32)).unwrap();
        term.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
        let buf = term.backend().buffer();
        let full: String = (0..32)
            .map(|y| (0..120).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");

        // No Braille characters (U+2800..U+28FF) or missing Linux VT glyphs (▓, ▏..▉, ▛▗▘▟, ►◄).
        assert!(
            !full.chars().any(|c| ('\u{2800}'..='\u{28FF}').contains(&c)),
            "Linux VT must not emit Braille glyphs:\n{full}"
        );
        for bad in ['▓', '▏', '▎', '▍', '▌', '▋', '▊', '▉', '►', '◄', '▗', '▛', '▘', '▟'] {
            assert!(
                !full.contains(bad),
                "Linux VT must not emit missing glyph {bad:?}:\n{full}"
            );
        }
        // Double border on active panel and clean 16-color Ubuntu palette.
        assert!(full.contains('╔') && full.contains('╗'), "active panel should use double border on VT:\n{full}");
        assert!(app.theme.limited_font);
        assert!(
            !app.ticker_moving(),
            "scrolling ticker must auto-throttle on Linux VT / serial consoles"
        );
    }

    #[test]
    fn ascii_display_mode_emits_pure_ascii_and_runtime_settings_override_works() {
        use ratatui::{Terminal, backend::TestBackend};
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::new(dir.path().to_path_buf(), dir.path().join("cfg.toml")).unwrap();
        app.set_display_override(crate::config::DisplayMode::Ascii);
        assert!(app.theme.ascii);
        assert!(!app.ticker_moving());
        app.switch_source(0, Source::Performance).unwrap();
        app.layout = Layout::Detail;

        let mut term = Terminal::new(TestBackend::new(120, 32)).unwrap();
        term.draw(|f| crate::ui::draw(f, &mut app)).unwrap();
        let buf = term.backend().buffer();
        let full: String = (0..32)
            .map(|y| (0..120).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        let non_ascii: Vec<char> = full.chars().filter(|c| !c.is_ascii()).collect();
        assert!(
            non_ascii.is_empty(),
            "ASCII mode must emit only 7-bit ASCII, found {non_ascii:?}:\n{full}"
        );
        assert!(full.contains('+') && full.contains('|') && full.contains('-'));

        // Cycling DisplayMode in Settings clears the CLI override and updates the live theme.
        app.change_setting(crate::settings::Setting::Display, 1);
        assert!(app.display_override.is_none());
        assert_eq!(app.config.display, crate::config::DisplayMode::Auto);
        assert!(!app.theme.ascii);
    }
}
