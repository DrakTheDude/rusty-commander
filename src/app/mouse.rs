//! Mouse click, double-click, and scroll wheel handling against `ui::draw` hit boxes.

use std::time::Instant;

use ratatui::crossterm::event::{KeyCode, KeyEvent, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Position;

use crate::provider::Source;

use super::{App, DOUBLE_CLICK, POPUP_SIDE, Popup, SETTINGS_SIDE};

impl App {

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
                Some(Popup::Help { scroll } | Popup::Approve { scroll, .. }) => {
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
        // Allow clicking ≡ Settings or ● Status to toggle/switch between those two popups,
        // without ever interrupting modal dialogs like Approve, Delete, or Transfer.
        let is_status_popup = matches!(
            &self.popup,
            Some(Popup::Info { title, .. }) if title == super::STATUS_TITLE
        );
        let top_bar_safe = self.popup.is_none()
            || matches!(self.popup, Some(Popup::Settings(_)))
            || is_status_popup;
        if self.hit.dash_button.contains(at) && top_bar_safe {
            self.armed = None;
            self.popup = None;
            self.toggle_dashboard();
            return;
        }
        if self.hit.settings_button.contains(at) && top_bar_safe {
            self.armed = None;
            if matches!(self.popup, Some(Popup::Settings(_))) {
                self.popup = None;
            } else {
                self.open_settings();
            }
            return;
        }
        if self.hit.badges.contains(at) && top_bar_safe {
            self.armed = None;
            if is_status_popup {
                self.popup = None;
            } else {
                self.show_system();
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
        // Inside Search options dialog: click selects a field; clicking a toggle row flips it.
        if let Some(rows) = self.hit.search_rows
            && rows.contains(at)
            && let Some(Popup::Search(dlg)) = &mut self.popup
        {
            let i = (m.row - rows.y) as usize;
            if i < super::popup::SearchField::ALL.len() {
                dlg.select_row(i);
                if !dlg.field().is_text() {
                    dlg.step_toggle(1);
                }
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
            if self.panels[side].provider.source() == Source::Dashboard {
                let clicked = self.hit.dash_cards.iter().position(|r| r.contains(at));
                if let Some(idx) = clicked {
                    let already = self.panels[side].cursor == idx;
                    self.panels[side].cursor = idx;
                    let double = self.last_click.is_some_and(|(t, s, i)| {
                        s == side && i == idx && t.elapsed() < DOUBLE_CLICK
                    });
                    if already || double {
                        self.last_click = None;
                        self.activate_cursor();
                    } else {
                        self.last_click = Some((Instant::now(), side, idx));
                    }
                } else {
                    self.last_click = None;
                }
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

}
