//! Modal popup state (`Popup`) and keyboard handling (`popup_key`).

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::durable_jobs::DurableSpec;
use crate::provider::Source;
use crate::provider::find::{SearchMode, SearchSpec};
use crate::settings::SettingsState;

use super::App;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchField {
    Query,
    Mode,
    FileGlob,
    Folder,
    Regex,
    Case,
    WholeWord,
    Hidden,
    SkipNoise,
    MaxSize,
}

impl SearchField {
    pub const ALL: [SearchField; 10] = [
        SearchField::Query,
        SearchField::Mode,
        SearchField::FileGlob,
        SearchField::Folder,
        SearchField::Regex,
        SearchField::Case,
        SearchField::WholeWord,
        SearchField::Hidden,
        SearchField::SkipNoise,
        SearchField::MaxSize,
    ];

    pub fn label(self) -> &'static str {
        match self {
            SearchField::Query => "Query",
            SearchField::Mode => "Search in",
            SearchField::FileGlob => "File filter",
            SearchField::Folder => "Folder",
            SearchField::Regex => "Regex",
            SearchField::Case => "Case",
            SearchField::WholeWord => "Whole word",
            SearchField::Hidden => "Hidden files",
            SearchField::SkipNoise => "Skip noise",
            SearchField::MaxSize => "Max size",
        }
    }

    pub fn hint(self) -> &'static str {
        match self {
            SearchField::Query => "Text, wildcard (*.rs in Name mode), or regex when enabled",
            SearchField::Mode => "Both (filenames + content), Content (grep), or Filename only",
            SearchField::FileGlob => "Optional comma/space globs, e.g. *.rs, *.toml, *.yaml",
            SearchField::Folder => "Starting folder (~ supported); walk stays on one filesystem",
            SearchField::Regex => "Linear-time regex (regex-lite): foo|bar, timeout\\s*=\\s*\\d+",
            SearchField::Case => "Ignore case (default) or exact case match",
            SearchField::WholeWord => "Match complete words only (word boundaries)",
            SearchField::Hidden => "Include dotfiles and .hidden directories in the walk",
            SearchField::SkipNoise => "Skip .git, target, node_modules, .venv, __pycache__, dist, build",
            SearchField::MaxSize => "Max file size scanned for Content (binaries always skipped)",
        }
    }

    pub fn is_text(self) -> bool {
        matches!(
            self,
            SearchField::Query | SearchField::FileGlob | SearchField::Folder
        )
    }
}

#[derive(Clone, Debug)]
pub struct SearchDialog {
    pub side: usize,
    pub selected: usize,
    /// Character index of the editing cursor inside the currently selected text field.
    pub cursor: usize,
    pub spec: SearchSpec,
    pub folder_input: String,
    pub error: Option<String>,
}

impl SearchDialog {
    pub fn new(side: usize, spec: SearchSpec) -> Self {
        let folder_input = spec.root.display().to_string();
        let cursor = spec.query.chars().count();
        Self {
            side,
            selected: 0,
            cursor,
            spec,
            folder_input,
            error: None,
        }
    }

    pub fn field(&self) -> SearchField {
        SearchField::ALL[self.selected]
    }

    pub fn select_row(&mut self, row: usize) {
        self.selected = row % SearchField::ALL.len();
        self.cursor = self.active_text().map_or(0, |s| s.chars().count());
    }

    pub fn active_text(&self) -> Option<&str> {
        match self.field() {
            SearchField::Query => Some(&self.spec.query),
            SearchField::FileGlob => Some(&self.spec.file_glob),
            SearchField::Folder => Some(&self.folder_input),
            _ => None,
        }
    }

    fn char_to_byte(s: &str, char_idx: usize) -> usize {
        s.char_indices().nth(char_idx).map_or(s.len(), |(b, _)| b)
    }

    pub fn insert_char(&mut self, c: char) {
        let cur = self.cursor;
        if let Some(buf) = self.active_text_mut() {
            let len = buf.chars().count();
            let pos = cur.min(len);
            let byte = Self::char_to_byte(buf, pos);
            buf.insert(byte, c);
            self.cursor = pos + 1;
            self.error = None;
        }
    }

    pub fn backspace(&mut self) {
        let cur = self.cursor;
        if let Some(buf) = self.active_text_mut() {
            let len = buf.chars().count();
            let pos = cur.min(len);
            if pos > 0 {
                let start = Self::char_to_byte(buf, pos - 1);
                let end = Self::char_to_byte(buf, pos);
                buf.replace_range(start..end, "");
                self.cursor = pos - 1;
                self.error = None;
            }
        }
    }

    pub fn delete_forward(&mut self) {
        let cur = self.cursor;
        if let Some(buf) = self.active_text_mut() {
            let len = buf.chars().count();
            let pos = cur.min(len);
            if pos < len {
                let start = Self::char_to_byte(buf, pos);
                let end = Self::char_to_byte(buf, pos + 1);
                buf.replace_range(start..end, "");
                self.cursor = pos;
                self.error = None;
            }
        }
    }

    pub fn move_left(&mut self, word: bool) {
        let Some(text) = self.active_text() else {
            return;
        };
        let chars: Vec<char> = text.chars().collect();
        let mut pos = self.cursor.min(chars.len());
        if !word {
            self.cursor = pos.saturating_sub(1);
            return;
        }
        let is_sep = |c: char| c.is_whitespace() || matches!(c, '/' | ',' | '.');
        while pos > 0 && is_sep(chars[pos - 1]) {
            pos -= 1;
        }
        while pos > 0 && !is_sep(chars[pos - 1]) {
            pos -= 1;
        }
        self.cursor = pos;
    }

    pub fn move_right(&mut self, word: bool) {
        let Some(text) = self.active_text() else {
            return;
        };
        let chars: Vec<char> = text.chars().collect();
        let mut pos = self.cursor.min(chars.len());
        if !word {
            self.cursor = (pos + 1).min(chars.len());
            return;
        }
        let is_sep = |c: char| c.is_whitespace() || matches!(c, '/' | ',' | '.');
        while pos < chars.len() && !is_sep(chars[pos]) {
            pos += 1;
        }
        while pos < chars.len() && is_sep(chars[pos]) {
            pos += 1;
        }
        self.cursor = pos;
    }

    pub fn delete_word_back(&mut self) {
        let cur = self.cursor;
        let Some(text) = self.active_text() else {
            return;
        };
        let chars: Vec<char> = text.chars().collect();
        let end_pos = cur.min(chars.len());
        if end_pos == 0 {
            return;
        }
        let is_sep = |c: char| c.is_whitespace() || matches!(c, '/' | ',');
        let mut start_pos = end_pos;
        while start_pos > 0 && is_sep(chars[start_pos - 1]) {
            start_pos -= 1;
        }
        while start_pos > 0 && !is_sep(chars[start_pos - 1]) {
            start_pos -= 1;
        }
        if let Some(buf) = self.active_text_mut() {
            let start_b = Self::char_to_byte(buf, start_pos);
            let end_b = Self::char_to_byte(buf, end_pos);
            buf.replace_range(start_b..end_b, "");
            self.cursor = start_pos;
            self.error = None;
        }
    }

    pub fn value_display(&self, field: SearchField) -> String {
        match field {
            SearchField::Query => self.spec.query.clone(),
            SearchField::Mode => self.spec.mode.label().into(),
            SearchField::FileGlob => self.spec.file_glob.clone(),
            SearchField::Folder => self.folder_input.clone(),
            SearchField::Regex => if self.spec.regex { "on" } else { "off" }.into(),
            SearchField::Case => if self.spec.case_sensitive {
                "match (Aa)"
            } else {
                "ignore"
            }
            .into(),
            SearchField::WholeWord => if self.spec.whole_word { "on" } else { "off" }.into(),
            SearchField::Hidden => if self.spec.include_hidden {
                "include"
            } else {
                "skip"
            }
            .into(),
            SearchField::SkipNoise => if self.spec.skip_noise {
                "on (.git, target, node_modules…)"
            } else {
                "off"
            }
            .into(),
            SearchField::MaxSize => self.spec.max_size_label().into(),
        }
    }

    pub fn active_text_mut(&mut self) -> Option<&mut String> {
        match self.field() {
            SearchField::Query => Some(&mut self.spec.query),
            SearchField::FileGlob => Some(&mut self.spec.file_glob),
            SearchField::Folder => Some(&mut self.folder_input),
            _ => None,
        }
    }

    pub fn step_toggle(&mut self, delta: isize) {
        self.error = None;
        match self.field() {
            SearchField::Mode => self.spec.mode = self.spec.mode.step(delta),
            SearchField::Regex => self.spec.regex = !self.spec.regex,
            SearchField::Case => self.spec.case_sensitive = !self.spec.case_sensitive,
            SearchField::WholeWord => self.spec.whole_word = !self.spec.whole_word,
            SearchField::Hidden => self.spec.include_hidden = !self.spec.include_hidden,
            SearchField::SkipNoise => self.spec.skip_noise = !self.spec.skip_noise,
            SearchField::MaxSize => self.spec.step_max_size(delta),
            _ => {}
        }
    }

    pub fn resolve_spec(&self, fallback_dir: &std::path::Path) -> SearchSpec {
        let mut s = self.spec.clone();
        let raw = self.folder_input.trim();
        s.root = if raw.is_empty() {
            fallback_dir.to_path_buf()
        } else {
            crate::tools::resolve_path(raw, fallback_dir)
        };
        if s.mode == SearchMode::Name && !s.file_glob.trim().is_empty() {
            // Keep file_glob as-is; walk_spec applies it cleanly.
        }
        s
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BenchSort {
    #[default]
    Score,
    Decode,
    Prefill,
    Ttft,
    Vram,
}

impl BenchSort {
    pub const ALL: [BenchSort; 5] = [
        BenchSort::Score,
        BenchSort::Decode,
        BenchSort::Prefill,
        BenchSort::Ttft,
        BenchSort::Vram,
    ];

    pub fn label(self) -> &'static str {
        match self {
            BenchSort::Score => "Score %",
            BenchSort::Decode => "Decode tok/s",
            BenchSort::Prefill => "Prefill tok/s",
            BenchSort::Ttft => "TTFT ms",
            BenchSort::Vram => "VRAM GiB",
        }
    }

    pub fn step(self, dir: i32) -> Self {
        let idx = Self::ALL.iter().position(|x| *x == self).unwrap_or(0) as i32;
        Self::ALL[(idx + dir).rem_euclid(Self::ALL.len() as i32) as usize]
    }
}

/// What a `Popup::Input` modal runs when the user presses `Enter`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InputAction {
    /// Submit a provider F-key action (e.g. Files `F7 Mkdir`, Network `F5 Mount`, K8s `Scale`).
    Provider { item: Option<String>, key: u8 },
    /// Apply permissions via `apply_chmod_prompt`.
    Chmod,
    /// Mark (`add = true`) or unmark (`add = false`) items matching a glob pattern (`+` / `-`).
    Mark { add: bool },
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
    /// F6 inside the Agent panel (when no approval gate is pending): interactive Bench Workbench.
    Bench {
        side: usize,
        selected: usize,
        sort: BenchSort,
        status: Option<(String, bool)>,
        batch_pick: bool,
    },
    /// Ctrl+B: saved folder bookmarks (Enter jumps, a/+ adds active folder, d/Del removes).
    Bookmarks {
        selected: usize,
    },
    /// Ctrl+F / F2 → Search / F7 Search: full query, mode, glob, folder, regex & filter options.
    Search(SearchDialog),
    /// Chunk 4 ephemeral approval gate for a `Gated` tool proposed by the Agent.
    /// Deliberately requires `A` to approve (never Enter reflex); `D`/`N`/`Esc` denies.
    Approve {
        side: usize,
        approval: Box<crate::tools::PendingApproval>,
        scroll: u16,
    },
    /// Focused single-line input modal (Mkdir, chmod, Mark/Unmark pattern, Mount, K8s Scale).
    Input {
        side: usize,
        title: String,
        label: String,
        hint: String,
        value: String,
        cursor: usize,
        action: InputAction,
    },
}

impl App {

    pub(super) fn popup_key(&mut self, key: KeyEvent) {
        // Ephemeral approval gate: ONLY `A` approves; Enter is deliberately not a yes.
        // Arrow/Page keys scroll the full argument + diff/content preview before deciding.
        if let Some(Popup::Approve {
            side,
            approval,
            scroll,
        }) = &mut self.popup
        {
            let side = *side;
            let expired = approval.is_expired();
            let summary = crate::provider::sanitize(&approval.summary);
            match key.code {
                KeyCode::Up | KeyCode::Char('k') => *scroll = scroll.saturating_sub(1),
                KeyCode::Down | KeyCode::Char('j') => {
                    *scroll = scroll.saturating_add(1).min(self.hit.help_max);
                }
                KeyCode::PageUp => *scroll = scroll.saturating_sub(10),
                KeyCode::PageDown => {
                    *scroll = scroll.saturating_add(10).min(self.hit.help_max);
                }
                KeyCode::Home => *scroll = 0,
                KeyCode::End => *scroll = self.hit.help_max,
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
        if let Some(Popup::Search(dlg)) = &mut self.popup {
            let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
            match key.code {
                KeyCode::Esc | KeyCode::F(10) => {
                    self.popup = None;
                }
                KeyCode::Up | KeyCode::BackTab => {
                    let prev = if dlg.selected == 0 {
                        SearchField::ALL.len() - 1
                    } else {
                        dlg.selected - 1
                    };
                    dlg.select_row(prev);
                }
                KeyCode::Down | KeyCode::Tab => {
                    let next = (dlg.selected + 1) % SearchField::ALL.len();
                    dlg.select_row(next);
                }
                KeyCode::Left => {
                    if dlg.field().is_text() {
                        dlg.move_left(ctrl);
                    } else {
                        dlg.step_toggle(-1);
                    }
                }
                KeyCode::Right => {
                    if dlg.field().is_text() {
                        dlg.move_right(ctrl);
                    } else {
                        dlg.step_toggle(1);
                    }
                }
                KeyCode::Home if dlg.field().is_text() => {
                    dlg.cursor = 0;
                }
                KeyCode::End if dlg.field().is_text() => {
                    dlg.cursor = dlg.active_text().map_or(0, |s| s.chars().count());
                }
                KeyCode::Delete if dlg.field().is_text() => {
                    dlg.delete_forward();
                }
                KeyCode::Char(' ') if !dlg.field().is_text() => {
                    dlg.step_toggle(1);
                }
                KeyCode::Char('u') if ctrl => {
                    if let Some(buf) = dlg.active_text_mut() {
                        buf.clear();
                        dlg.cursor = 0;
                        dlg.error = None;
                    }
                }
                KeyCode::Char('w') if ctrl => {
                    dlg.delete_word_back();
                }
                KeyCode::Backspace => {
                    dlg.backspace();
                }
                KeyCode::Char(c) if !ctrl && !c.is_control() => {
                    dlg.insert_char(c);
                }
                KeyCode::Enter => {
                    let side = dlg.side;
                    let fallback = self.panels[side].last_dir.clone();
                    let spec = dlg.resolve_spec(&fallback);
                    match self.try_start_search(side, spec) {
                        Ok(()) => {
                            self.popup = None;
                        }
                        Err(e) => {
                            if let Some(Popup::Search(d)) = &mut self.popup {
                                d.error = Some(format!("{e:#}"));
                            }
                        }
                    }
                }
                _ => {}
            }
            return;
        }
        if let Some(Popup::Bookmarks { selected }) = &mut self.popup {
            match key.code {
                KeyCode::Up | KeyCode::Char('k') => *selected = selected.saturating_sub(1),
                KeyCode::Down | KeyCode::Char('j') => {
                    *selected = (*selected + 1).min(self.config.bookmarks.len().saturating_sub(1));
                }
                KeyCode::Char('a' | 'A' | '+') => {
                    if let Some(dir) = self.panels[self.active].provider.current_dir() {
                        let s = dir.display().to_string();
                        if !self.config.bookmarks.contains(&s) {
                            self.config.bookmarks.push(s.clone());
                            *selected = self.config.bookmarks.len().saturating_sub(1);
                            self.save_config();
                            self.verdict(format!("Bookmarked {s}"), false);
                        } else {
                            self.info("Folder is already bookmarked");
                        }
                    } else {
                        self.message_error("Open a Files panel to bookmark a folder".into());
                    }
                }
                KeyCode::Char('d' | 'D') | KeyCode::Delete => {
                    if *selected < self.config.bookmarks.len() {
                        let removed = self.config.bookmarks.remove(*selected);
                        *selected = (*selected).min(self.config.bookmarks.len().saturating_sub(1));
                        self.save_config();
                        self.verdict(format!("Removed bookmark {removed}"), false);
                    }
                }
                KeyCode::Enter => {
                    let target = self
                        .config
                        .bookmarks
                        .get(*selected)
                        .map(std::path::PathBuf::from);
                    self.popup = None;
                    if let Some(dir) = target
                        && let Err(e) = self.open_files(self.active, dir, None)
                    {
                        self.error(e);
                    }
                }
                KeyCode::Esc | KeyCode::F(10) | KeyCode::Char('q' | 'Q') => self.popup = None,
                _ => {}
            }
            return;
        }
        if let Some(Popup::FileView(fv)) = &mut self.popup {
            let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
            if fv.searching {
                match key.code {
                    KeyCode::Down | KeyCode::Right if ctrl => {
                        fv.next_match(true);
                    }
                    KeyCode::Up | KeyCode::Left if ctrl => {
                        fv.next_match(false);
                    }
                    KeyCode::Up => {
                        fv.searching = false;
                        fv.scroll = fv.scroll.min(self.hit.help_max).saturating_sub(1);
                    }
                    KeyCode::Down => {
                        fv.searching = false;
                        fv.scroll = fv.scroll.saturating_add(1).min(self.hit.help_max);
                    }
                    KeyCode::PageUp => {
                        fv.searching = false;
                        fv.scroll = fv.scroll.min(self.hit.help_max).saturating_sub(16);
                    }
                    KeyCode::PageDown => {
                        fv.searching = false;
                        fv.scroll = fv.scroll.saturating_add(16).min(self.hit.help_max);
                    }
                    KeyCode::Home => {
                        fv.searching = false;
                        fv.scroll = 0;
                    }
                    KeyCode::End => {
                        fv.searching = false;
                        fv.scroll = self.hit.help_max;
                    }
                    KeyCode::Esc => {
                        fv.clear_search();
                    }
                    KeyCode::Enter => {
                        fv.searching = false;
                    }
                    KeyCode::Backspace => {
                        fv.search.pop();
                        fv.update_search();
                    }
                    KeyCode::Char(c) if !ctrl && !c.is_control() => {
                        fv.search.push(c);
                        fv.update_search();
                    }
                    _ => {}
                }
                return;
            }
            match key.code {
                KeyCode::Down | KeyCode::Right if ctrl => fv.next_match(true),
                KeyCode::Up | KeyCode::Left if ctrl => fv.next_match(false),
                KeyCode::Up | KeyCode::Char('k') => {
                    fv.scroll = fv.scroll.min(self.hit.help_max).saturating_sub(1);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    fv.scroll = fv.scroll.saturating_add(1).min(self.hit.help_max);
                }
                KeyCode::PageUp => {
                    fv.scroll = fv.scroll.min(self.hit.help_max).saturating_sub(16);
                }
                KeyCode::PageDown | KeyCode::Char(' ') => {
                    fv.scroll = fv.scroll.saturating_add(16).min(self.hit.help_max);
                }
                KeyCode::Home | KeyCode::Char('g') => fv.scroll = 0,
                KeyCode::End | KeyCode::Char('G') => fv.scroll = self.hit.help_max,
                KeyCode::Char('/') => {
                    fv.searching = true;
                    fv.search.clear();
                    fv.matches.clear();
                    fv.match_idx = 0;
                }
                KeyCode::Char('n') => fv.next_match(true),
                KeyCode::Char('N') => fv.next_match(false),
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
                KeyCode::Esc if !fv.search.is_empty() => {
                    fv.clear_search();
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
            (
                Some(Popup::Bench {
                    side,
                    selected,
                    sort,
                    batch_pick,
                    ..
                }),
                _,
            ) => {
                let side = *side;
                let cur_sel = *selected;
                let cur_sort = *sort;
                if *batch_pick {
                    match key.code {
                        KeyCode::Esc | KeyCode::Char('b' | 'B') => {
                            if let Some(Popup::Bench { batch_pick, .. }) = &mut self.popup {
                                *batch_pick = false;
                            }
                        }
                        KeyCode::Char('1' | 'q' | 'Q') => {
                            self.popup = None;
                            self.start_batch_bench_all(side, 1);
                        }
                        KeyCode::Char('3' | 'f' | 'F') => {
                            self.popup = None;
                            self.start_batch_bench_all(side, 3);
                        }
                        _ => {}
                    }
                    return;
                }
                let mut rows = self.sorted_bench_results(side, cur_sort);
                match key.code {
                    KeyCode::Esc | KeyCode::F(10) => {
                        self.popup = None;
                    }
                    KeyCode::Up | KeyCode::Char('k') => {
                        if let Some(Popup::Bench { selected, .. }) = &mut self.popup {
                            *selected = cur_sel.saturating_sub(1);
                        }
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        if let Some(Popup::Bench { selected, .. }) = &mut self.popup {
                            *selected = (cur_sel + 1).min(rows.len().saturating_sub(1));
                        }
                    }
                    KeyCode::Right | KeyCode::Char('s' | 'S') => {
                        let next_sort = cur_sort.step(1);
                        rows = self.sorted_bench_results(side, next_sort);
                        if let Some(Popup::Bench { sort, selected, .. }) = &mut self.popup {
                            *sort = next_sort;
                            *selected = cur_sel.min(rows.len().saturating_sub(1));
                        }
                    }
                    KeyCode::Left => {
                        let next_sort = cur_sort.step(-1);
                        rows = self.sorted_bench_results(side, next_sort);
                        if let Some(Popup::Bench { sort, selected, .. }) = &mut self.popup {
                            *sort = next_sort;
                            *selected = cur_sel.min(rows.len().saturating_sub(1));
                        }
                    }
                    KeyCode::Char('b' | 'B') | KeyCode::F(7) => {
                        if let Some(Popup::Bench { batch_pick, .. }) = &mut self.popup {
                            *batch_pick = true;
                        }
                    }
                    KeyCode::Char('f' | 'F') => {
                        if let Some(picked) = rows.get(cur_sel).map(|r| r.model.clone()) {
                            self.set_typed_setting(crate::settings::Setting::LlmModel, picked);
                            self.popup = None;
                            if let Err(e) = self.panels[side].provider.start_full_bench() {
                                self.error(e);
                            }
                        }
                    }
                    KeyCode::Char('r' | 'R') => {
                        if let Some(picked) = rows.get(cur_sel).map(|r| r.model.clone()) {
                            self.set_typed_setting(crate::settings::Setting::LlmModel, picked);
                            self.popup = None;
                            self.perform(side, 0, 7, None);
                        }
                    }
                    KeyCode::Enter => {
                        if let Some(picked) = rows.get(cur_sel).map(|r| r.model.clone()) {
                            self.set_typed_setting(
                                crate::settings::Setting::LlmModel,
                                picked.clone(),
                            );
                            self.popup = None;
                            self.verdict(format!("Model: {picked}"), false);
                        } else {
                            self.popup = None;
                        }
                    }
                    KeyCode::Char('e' | 'E') => {
                        let res = self.export_bench_report(side, cur_sort);
                        if let Some(Popup::Bench { status: st, .. }) = &mut self.popup {
                            *st = Some(match res {
                                Ok(msg) => (msg, false),
                                Err(e) => (format!("{e:#}"), true),
                            });
                        }
                    }
                    KeyCode::Char('d' | 'D') | KeyCode::Delete => {
                        if let Some((picked, is_full)) =
                            rows.get(cur_sel).map(|r| (r.model.clone(), r.runs > 1))
                        {
                            let removed = self.panels[side]
                                .provider
                                .remove_bench_result(&picked, is_full);
                            if removed {
                                self.top_bench_dirty = true;
                            }
                            let remaining = self.sorted_bench_results(side, cur_sort).len();
                            if let Some(Popup::Bench {
                                selected,
                                status: st,
                                ..
                            }) = &mut self.popup
                            {
                                *selected = cur_sel.min(remaining.saturating_sub(1));
                                if removed {
                                    let kind = if is_full { "Full 3×" } else { "Quick" };
                                    *st = Some((format!("Removed {picked} ({kind})"), false));
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            (
                Some(Popup::Input {
                    side,
                    value,
                    cursor,
                    action,
                    ..
                }),
                _,
            ) => {
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                match key.code {
                    KeyCode::Esc | KeyCode::F(10) => self.popup = None,
                    KeyCode::Enter => {
                        let side = *side;
                        let input = value.clone();
                        let action = action.clone();
                        self.popup = None;
                        match action {
                            InputAction::Provider { item, key } => {
                                let panel = &self.panels[side];
                                let idx = item
                                    .and_then(|k| panel.index_of(&k))
                                    .unwrap_or(panel.cursor);
                                self.perform(side, idx, key, Some(&input));
                            }
                            InputAction::Chmod => {
                                self.apply_chmod_prompt(side, &input);
                            }
                            InputAction::Mark { add } => {
                                let n = self.panels[side].mark_matching(input.trim(), add);
                                let total = self.panels[side].marks.len();
                                self.info(format!(
                                    "{} {n}; {total} marked",
                                    if add { "Marked" } else { "Unmarked" }
                                ));
                            }
                        }
                    }
                    KeyCode::Left => *cursor = cursor.saturating_sub(1),
                    KeyCode::Right => {
                        let len = value.chars().count();
                        *cursor = (*cursor + 1).min(len);
                    }
                    KeyCode::Home => *cursor = 0,
                    KeyCode::End => *cursor = value.chars().count(),
                    KeyCode::Char('u') if ctrl => {
                        value.clear();
                        *cursor = 0;
                    }
                    KeyCode::Char('v') if ctrl => {
                        if let Some(text) = super::clipboard::read_system_clipboard() {
                            let clean: String = text
                                .chars()
                                .filter(|c| *c != '\n' && *c != '\r' && !c.is_control())
                                .collect();
                            let byte = value
                                .char_indices()
                                .nth(*cursor)
                                .map_or(value.len(), |(i, _)| i);
                            value.insert_str(byte, &clean);
                            *cursor += clean.chars().count();
                        }
                    }
                    KeyCode::Backspace => {
                        if *cursor > 0 {
                            *cursor -= 1;
                            if let Some((i, _)) = value.char_indices().nth(*cursor) {
                                value.remove(i);
                            }
                        }
                    }
                    KeyCode::Delete => {
                        if let Some((i, _)) = value.char_indices().nth(*cursor) {
                            value.remove(i);
                        }
                    }
                    KeyCode::Char(c) if !ctrl && !c.is_control() => {
                        let byte = value
                            .char_indices()
                            .nth(*cursor)
                            .map_or(value.len(), |(i, _)| i);
                        value.insert(byte, c);
                        *cursor += 1;
                    }
                    _ => {}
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
                } else if src == Source::Find {
                    self.open_search_dialog();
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
}
