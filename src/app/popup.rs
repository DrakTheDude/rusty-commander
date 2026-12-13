//! Modal popup state (`Popup`) and keyboard handling (`popup_key`).

use ratatui::crossterm::event::{KeyCode, KeyEvent};

use crate::durable_jobs::DurableSpec;
use crate::provider::Source;
use crate::settings::SettingsState;

use super::App;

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
    /// Ctrl+B: saved folder bookmarks (Enter jumps, a/+ adds active folder, d/Del removes).
    Bookmarks {
        selected: usize,
    },
    /// Chunk 4 ephemeral approval gate for a `Gated` tool proposed by the Agent.
    /// Deliberately requires `A` to approve (never Enter reflex); `D`/`N`/`Esc` denies.
    Approve {
        side: usize,
        approval: Box<crate::tools::PendingApproval>,
        scroll: u16,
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
            if fv.searching {
                match key.code {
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
                    KeyCode::Char(c) if !c.is_control() => {
                        fv.search.push(c);
                        fv.update_search();
                    }
                    _ => {}
                }
                return;
            }
            match key.code {
                KeyCode::Up | KeyCode::Char('k') => fv.scroll = fv.scroll.saturating_sub(1),
                KeyCode::Down | KeyCode::Char('j') => {
                    fv.scroll = fv.scroll.saturating_add(1).min(self.hit.help_max)
                }
                KeyCode::PageUp => fv.scroll = fv.scroll.saturating_sub(16),
                KeyCode::PageDown | KeyCode::Char(' ') => {
                    fv.scroll = fv.scroll.saturating_add(16).min(self.hit.help_max)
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
}
