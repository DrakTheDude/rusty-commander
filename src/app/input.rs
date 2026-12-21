//! Keyboard routing, live search filtering, cursor movement, and command-line execution.

use std::path::{Path, PathBuf};
use std::time::Instant;

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::durable_jobs::DurableSpec;
use crate::provider::{Source, TerminalRun};

use super::{
    App, BACKSPACE_HOLD, CHMOD_PROMPT, FIND_PROMPT, Layout, MARK_PROMPT, Popup,
    UNMARK_PROMPT, home,
};

impl App {
    /// Enter on the cursor row (also a double click): open, run, go up on `..`.
    pub(super) fn activate_cursor(&mut self) {
        if !self.panels[self.active].has_selection() {
            self.error(anyhow::anyhow!("No row matches the filter (Esc clears it)"));
            return;
        }
        let idx = self.panels[self.active].cursor;
        if let Some(cards) = self.panels[self.active].provider.dashboard_cards() {
            if let Some(card) = cards.get(idx) {
                let target = card.target;
                let why = card.unavailable_reason.clone();
                let avail = card.available;
                match target {
                    Some(src) if avail => self.open_from_dashboard(src),
                    Some(_) => {
                        self.message_error(why.unwrap_or_else(|| "Panel unavailable".into()));
                    }
                    None => self.show_system(),
                }
            }
            return;
        }
        let r = self.panels[self.active].provider.activate(idx);
        self.apply_nav(r);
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
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                if self.panels[self.active]
                    .provider
                    .pending_approval()
                    .is_some()
                {
                    self.open_agent_gate(self.active);
                } else {
                    self.open_bench_board(self.active);
                }
            }
            KeyCode::F(7)
                if self.is_agent_active()
                    && key.modifiers.contains(KeyModifiers::SHIFT)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                self.trigger_full_bench(armed);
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
            KeyCode::Char('s' | 'S')
                if key.modifiers.contains(KeyModifiers::ALT)
                    && self.panels[self.active].provider.source() == Source::Files =>
            {
                self.change_setting(crate::settings::Setting::FileSort, 1);
                self.info(format!("File sort: {}", self.config.file_sort.label()));
            }
            KeyCode::Char('p' | 'P')
                if key.modifiers.contains(KeyModifiers::ALT)
                    && self.panels[self.active].provider.source() == Source::Files =>
            {
                self.ask_chmod();
            }
            KeyCode::Char('b' | 'B') if ctrl => {
                self.popup = Some(Popup::Bookmarks { selected: 0 });
            }
            KeyCode::Char('d' | 'D') if ctrl => {
                self.cancel_prompt();
                self.toggle_dashboard();
            }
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
                if self.layout == Layout::Full
                    && self.panels[self.active].provider.source() == Source::Dashboard
                {
                    let p = &mut self.panels[self.active];
                    let shown = p.visible();
                    if !shown.is_empty() {
                        let pos = shown.iter().position(|&i| i == p.cursor).unwrap_or(0);
                        p.cursor = shown[(pos + 1) % shown.len()];
                    }
                } else {
                    self.active = self.other();
                }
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
                let add = c == '+';
                self.popup = Some(Popup::Input {
                    side: self.active,
                    title: if add {
                        "Mark by Pattern".into()
                    } else {
                        "Unmark by Pattern".into()
                    },
                    label: "Filename pattern".into(),
                    hint: "e.g. *.* (all), *.txt, *.log, or part of a name".into(),
                    value: String::new(),
                    cursor: 0,
                    action: crate::app::InputAction::Mark { add },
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
            // Optional Vim navigation when enabled in Settings and command line is empty.
            KeyCode::Char(c @ ('j' | 'k' | 'h' | 'l' | 'g' | 'G' | '/'))
                if self.config.vim_keys
                    && !ctrl
                    && !key.modifiers.contains(KeyModifiers::ALT)
                    && !self.is_agent_active()
                    && self.cmdline.is_empty()
                    && self.prompt.is_none() =>
            {
                match c {
                    'j' => {
                        let step = if self.panels[self.active].provider.source() == Source::Dashboard {
                            self.hit.dash_cols.max(1) as isize
                        } else {
                            1
                        };
                        self.move_cursor(step);
                    }
                    'k' => {
                        let step = if self.panels[self.active].provider.source() == Source::Dashboard {
                            self.hit.dash_cols.max(1) as isize
                        } else {
                            1
                        };
                        self.move_cursor(-step);
                    }
                    'h' => {
                        if self.panels[self.active].provider.source() == Source::Dashboard {
                            self.move_cursor(-1);
                        } else {
                            let r = self.panels[self.active].provider.back();
                            self.apply_nav(r);
                        }
                    }
                    'l' => {
                        if self.panels[self.active].provider.source() == Source::Dashboard {
                            self.move_cursor(1);
                        } else {
                            self.activate_cursor();
                        }
                    }
                    'g' => {
                        let p = &mut self.panels[self.active];
                        if let Some(&first) = p.selectable().first() {
                            p.cursor = first;
                        }
                    }
                    'G' => {
                        let p = &mut self.panels[self.active];
                        if let Some(&last) = p.selectable().last() {
                            p.cursor = last;
                        }
                    }
                    '/' => {
                        let p = &mut self.panels[self.active];
                        p.searching = true;
                        p.filter.clear();
                    }
                    _ => {}
                }
            }
            KeyCode::Up => {
                let step = if self.panels[self.active].provider.source() == Source::Dashboard {
                    self.hit.dash_cols.max(1) as isize
                } else {
                    1
                };
                self.move_cursor(-step);
            }
            KeyCode::Down => {
                let step = if self.panels[self.active].provider.source() == Source::Dashboard {
                    self.hit.dash_cols.max(1) as isize
                } else {
                    1
                };
                self.move_cursor(step);
            }
            KeyCode::PageUp => self.move_cursor(-20),
            KeyCode::PageDown => self.move_cursor(20),
            KeyCode::Left if ctrl => self.cmdline_move_word_left(),
            KeyCode::Right if ctrl => self.cmdline_move_word_right(),
            KeyCode::Left => {
                if self.panels[self.active].provider.source() == Source::Dashboard
                    && self.cmdline.is_empty()
                    && self.prompt.is_none()
                {
                    self.move_cursor(-1);
                } else {
                    self.cmdline_move_left();
                }
            }
            KeyCode::Right => {
                if self.panels[self.active].provider.source() == Source::Dashboard
                    && self.cmdline.is_empty()
                    && self.prompt.is_none()
                {
                    self.move_cursor(1);
                } else {
                    self.cmdline_move_right();
                }
            }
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
                } else if idle && p.provider.source() == Source::Dashboard {
                    self.toggle_dashboard();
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
    pub(super) fn search_key(&mut self, key: KeyEvent) -> bool {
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



    pub(super) fn cancel_prompt(&mut self) {
        self.history.stop_browsing();
        self.panels[self.active].provider.chat_prompt_reset();
        self.prompt = None;
        self.clear_cmdline();
    }

    pub(super) fn move_cursor(&mut self, delta: isize) {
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



    pub(super) fn enter(&mut self) {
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
            if p.key == CHMOD_PROMPT {
                self.apply_chmod_prompt(p.side, &input);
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
}
