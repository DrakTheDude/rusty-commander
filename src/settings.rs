//! The settings popup (Ctrl+S, or ≡ Settings in the top bar). Every change applies at once and is
//! saved at once; there is no "OK" to forget.

use ratatui::crossterm::event::{KeyCode, KeyEvent};

use crate::app::{App, Layout, Popup};
use crate::config::{DisplayMode, FileSort, Headline, LayoutPref, Refresh, StartupView, UiStyle};
use crate::theme::Theme;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Setting {
    Editor,
    Skin,
    Display,
    UiStyle,
    FileSort,
    VimKeys,
    StartupView,
    Layout,
    RestoreSession,
    Refresh,
    Hidden,
    Mouse,
    Headline,
    Confirm,
    UseTrash,
    LlmUrl,
    LlmModel,
    LlmApiKeyEnv,
}

impl Setting {
    pub const ALL: [Setting; 18] = [
        Setting::Editor,
        Setting::Skin,
        Setting::Display,
        Setting::UiStyle,
        Setting::FileSort,
        Setting::VimKeys,
        Setting::StartupView,
        Setting::Layout,
        Setting::RestoreSession,
        Setting::Refresh,
        Setting::Hidden,
        Setting::Mouse,
        Setting::Headline,
        Setting::Confirm,
        Setting::UseTrash,
        Setting::LlmUrl,
        Setting::LlmModel,
        Setting::LlmApiKeyEnv,
    ];

    pub fn is_typed(self) -> bool {
        matches!(
            self,
            Setting::Editor | Setting::LlmUrl | Setting::LlmApiKeyEnv
        )
    }

    pub fn label(self) -> &'static str {
        match self {
            Setting::Editor => "Editor",
            Setting::Skin => "Skin",
            Setting::Display => "Display mode",
            Setting::UiStyle => "UI style",
            Setting::FileSort => "File sort",
            Setting::VimKeys => "Vim navigation",
            Setting::StartupView => "Startup view",
            Setting::Layout => "Layout at start",
            Setting::RestoreSession => "Restore session",
            Setting::Refresh => "Auto-refresh",
            Setting::Hidden => "Hidden files",
            Setting::Mouse => "Mouse",
            Setting::Headline => "Headline",
            Setting::Confirm => "Confirm copy/move",
            Setting::UseTrash => "Delete to Trash",
            Setting::LlmUrl => "LLM endpoint",
            Setting::LlmModel => "LLM model",
            Setting::LlmApiKeyEnv => "LLM API key env",
        }
    }

    pub fn hint(self) -> &'static str {
        match self {
            Setting::Editor => {
                "Enter to type; empty = auto ($VISUAL, $EDITOR, nano); GUI editors need --wait"
            }
            Setting::Skin => "also Ctrl+T",
            Setting::Display => {
                "auto / truecolor / 256 / 16-color / ASCII (fix tmux or serial console live)"
            }
            Setting::UiStyle => {
                "rich: shadows, backdrop dim, gradients, zebra rows & transitions; flat: solid"
            }
            Setting::FileSort => "Files panel order: name, size, modified, or extension (also Alt+S)",
            Setting::VimKeys => "on: j/k/h/l/g/G and / navigate panels when command line is empty",
            Setting::StartupView => {
                "first launch / when Restore session is off: 2.0 Dashboard grid or dual Files"
            }
            Setting::Layout => "starting layout when Restore session is off (F9 changes live)",
            Setting::RestoreSession => {
                "on: reopen last panels, folders, active side & layout on start"
            }
            Setting::Refresh => "how often panels re-read on their own",
            Setting::Hidden => "dot-files in Files panels",
            Setting::Mouse => "on: click ≡, rows, keys; select text with Shift+drag",
            Setting::Headline => "the bar under the menu when nothing runs: scroll or still",
            Setting::Confirm => "off: F5/F6 act at once; a name already taken still asks",
            Setting::UseTrash => "on: F8 moves Files items to XDG Trash (~/.local/share/Trash)",
            Setting::LlmUrl => "Enter to type; ← → cycles llama-swap (:9292) / Ollama (:11434)",
            Setting::LlmModel => {
                "← → / Enter rotates live models from the LLM endpoint (also F5 in Agent)"
            }
            Setting::LlmApiKeyEnv => {
                "Env var name for Bearer auth (never stores secrets in config.toml)"
            }
        }
    }
}

#[derive(Default)]
pub struct SettingsState {
    pub selected: usize,
    /// Typing a new editor command.
    pub editing: Option<String>,
    /// Last save result: text, is_error.
    pub status: Option<(String, bool)>,
}

pub fn layout_from(p: LayoutPref) -> Layout {
    match p {
        LayoutPref::Split => Layout::Split,
        LayoutPref::Detail => Layout::Detail,
        LayoutPref::Full => Layout::Full,
    }
}

pub fn layout_pref_from(l: Layout) -> LayoutPref {
    match l {
        Layout::Split => LayoutPref::Split,
        Layout::Detail => LayoutPref::Detail,
        Layout::Full => LayoutPref::Full,
    }
}

fn cycle<T: Copy + PartialEq>(all: &[T], cur: T, dir: i32) -> T {
    let i = all.iter().position(|x| *x == cur).unwrap_or(0) as i32;
    all[(i + dir).rem_euclid(all.len() as i32) as usize]
}

fn on_off(b: bool) -> String {
    if b { "on".into() } else { "off".into() }
}

impl App {
    /// The value shown for a setting, as the person would say it.
    pub fn setting_value(&self, s: Setting) -> String {
        let c = &self.config;
        match s {
            Setting::Editor => {
                let (cmd, from) = c.resolved_editor();
                if c.editor.trim().is_empty() {
                    format!("auto → {cmd} ({from})")
                } else {
                    cmd
                }
            }
            Setting::Skin => self.theme.name.to_string(),
            Setting::Display => {
                let effective = self.effective_caps();
                if let Some(cli_mode) = self.display_override {
                    format!("{} (CLI)", cli_mode.label())
                } else if c.display == DisplayMode::Auto {
                    format!("auto → {}", effective.summary())
                } else {
                    c.display.label().to_string()
                }
            }
            Setting::UiStyle => {
                if c.ui_style == UiStyle::Rich && !self.theme.rich {
                    "rich (flat on this TTY)".into()
                } else {
                    c.ui_style.label().to_string()
                }
            }
            Setting::FileSort => c.file_sort.label().to_string(),
            Setting::VimKeys => on_off(c.vim_keys),
            Setting::StartupView => {
                let base = c.startup_view.label();
                if c.restore_session
                    && self.session_file.as_ref().is_some_and(|p| p.exists())
                {
                    format!("{base} (Restore session overrides)")
                } else {
                    base.to_string()
                }
            }
            Setting::Layout => {
                let base = layout_from(c.layout).label();
                if c.restore_session
                    && self.session_file.as_ref().is_some_and(|p| p.exists())
                {
                    format!("{base} (Restore session overrides)")
                } else {
                    base.to_string()
                }
            }
            Setting::RestoreSession => on_off(c.restore_session),
            Setting::Refresh => c.refresh.label().to_string(),
            Setting::Hidden => if c.show_hidden { "shown" } else { "hidden" }.to_string(),
            Setting::Mouse => on_off(c.mouse),
            Setting::Confirm => on_off(c.confirm_transfer),
            Setting::UseTrash => on_off(c.use_trash),
            Setting::Headline => match c.headline {
                Headline::Scroll => "scroll".into(),
                Headline::Still => "still".into(),
            },
            Setting::LlmUrl => {
                let u = c.llm_url.trim();
                if u.is_empty() {
                    format!("(none) — e.g. {}", crate::llm::DEFAULT_LLM_URL)
                } else {
                    u.to_string()
                }
            }
            Setting::LlmModel => {
                let m = c.llm_model.trim();
                let models = self.probe.llm_models();
                if m.is_empty() {
                    if models.is_empty() {
                        "(LLM offline)".into()
                    } else {
                        format!("{} (1/{})", models[0], models.len())
                    }
                } else if !models.is_empty() {
                    if let Some(pos) = models.iter().position(|x| x == m) {
                        format!("{m} ({}/{})", pos + 1, models.len())
                    } else {
                        format!("{m} (not on server)")
                    }
                } else {
                    m.to_string()
                }
            }
            Setting::LlmApiKeyEnv => {
                let var = c.llm_api_key_env.trim();
                let name = if var.is_empty() {
                    crate::llm::DEFAULT_API_KEY_ENV
                } else {
                    var
                };
                if std::env::var(name).is_ok_and(|v| !v.trim().is_empty()) {
                    format!("${name} (set)")
                } else {
                    format!("${name} (unset → local)")
                }
            }
        }
    }

    pub fn open_settings(&mut self) {
        self.probe.refresh();
        self.popup = Some(Popup::Settings(SettingsState::default()));
    }

    /// Change one setting by one step, apply it, and save.
    pub fn change_setting(&mut self, s: Setting, dir: i32) {
        let c = &mut self.config;
        match s {
            Setting::Editor => return, // typed, not cycled
            Setting::Skin => {
                let names: Vec<&str> = Theme::ALL.iter().map(|t| t().name).collect();
                let cur = names
                    .iter()
                    .position(|n| n.eq_ignore_ascii_case(&c.skin))
                    .unwrap_or(0);
                let next = (cur as i32 + dir).rem_euclid(names.len() as i32) as usize;
                c.skin = names[next].to_lowercase();
            }
            Setting::Display => {
                let cur = self.display_override.take().unwrap_or(c.display);
                c.display = cycle(&DisplayMode::ALL, cur, dir);
            }
            Setting::UiStyle => c.ui_style = cycle(&UiStyle::ALL, c.ui_style, dir),
            Setting::FileSort => c.file_sort = cycle(&FileSort::ALL, c.file_sort, dir),
            Setting::VimKeys => c.vim_keys = !c.vim_keys,
            Setting::StartupView => {
                c.startup_view = cycle(&StartupView::ALL, c.startup_view, dir);
            }
            Setting::Layout => {
                use LayoutPref::*;
                c.layout = cycle(&[Split, Detail, Full], c.layout, dir);
                self.layout = layout_from(c.layout);
            }
            Setting::RestoreSession => c.restore_session = !c.restore_session,
            Setting::Refresh => c.refresh = cycle(&Refresh::ALL, c.refresh, dir),
            Setting::Hidden => c.show_hidden = !c.show_hidden,
            Setting::Mouse => c.mouse = !c.mouse,
            Setting::Confirm => c.confirm_transfer = !c.confirm_transfer,
            Setting::UseTrash => c.use_trash = !c.use_trash,
            Setting::Headline => {
                c.headline = match c.headline {
                    Headline::Scroll => Headline::Still,
                    Headline::Still => Headline::Scroll,
                }
            }
            Setting::LlmUrl => {
                let presets = crate::llm::URL_PRESETS;
                let cur = presets
                    .iter()
                    .position(|p| p.eq_ignore_ascii_case(c.llm_url.trim()))
                    .unwrap_or(presets.len() - 1);
                let next = (cur as i32 + dir).rem_euclid(presets.len() as i32) as usize;
                c.llm_url = presets[next].to_string();
            }
            Setting::LlmModel => {
                let mut models = self.probe.llm_models();
                if models.is_empty()
                    && let Ok(live) =
                        crate::llm::list_models(&c.llm_url, std::time::Duration::from_secs(2))
                {
                    self.probe.set_llm_models(live.clone());
                    models = live;
                }
                if models.is_empty() {
                    if let Some(Popup::Settings(st)) = &mut self.popup {
                        st.status = Some((
                            "LLM endpoint unreachable — start llama-swap/Ollama or edit endpoint"
                                .into(),
                            true,
                        ));
                    }
                    return;
                }
                let cur = models
                    .iter()
                    .position(|m| m == c.llm_model.trim())
                    .unwrap_or(models.len() - 1);
                let next = (cur as i32 + dir).rem_euclid(models.len() as i32) as usize;
                c.llm_model = models[next].clone();
            }
            Setting::LlmApiKeyEnv => return,
        }
        self.apply_config();
        self.save_config();
    }

    pub fn set_typed_setting(&mut self, s: Setting, value: String) {
        let trimmed = value.trim().to_string();
        match s {
            Setting::Editor => self.config.editor = trimmed,
            Setting::LlmUrl => self.config.llm_url = trimmed,
            Setting::LlmModel => self.config.llm_model = trimmed,
            Setting::LlmApiKeyEnv => self.config.llm_api_key_env = trimmed,
            _ => return,
        }
        self.apply_config();
        self.save_config();
    }

    pub(crate) fn save_config(&mut self) {
        let status = match self.store.save(&self.config) {
            Ok(()) => (format!("saved to {}", self.store.path.display()), false),
            Err(e) => (format!("{e:#}"), true),
        };
        match &mut self.popup {
            Some(Popup::Settings(st)) => st.status = Some(status),
            // Changed from outside the popup (Ctrl+T): only speak up if it failed.
            _ if status.1 => self.message_error(status.0),
            _ => {}
        }
    }

    pub fn settings_key(&mut self, key: KeyEvent) {
        let Some(Popup::Settings(st)) = &mut self.popup else {
            return;
        };
        let n = Setting::ALL.len();
        let s = Setting::ALL[st.selected];
        if let Some(buf) = &mut st.editing {
            let ctrl = key
                .modifiers
                .contains(ratatui::crossterm::event::KeyModifiers::CONTROL);
            match key.code {
                KeyCode::Char('u' | 'U') if ctrl => buf.clear(),
                KeyCode::Char('v' | 'V') if ctrl => self.paste_from_clipboard(),
                KeyCode::Char(ch) if !ctrl => buf.push(ch),
                KeyCode::Backspace => {
                    buf.pop();
                }
                KeyCode::Esc => st.editing = None,
                KeyCode::Enter => {
                    let val = st.editing.take().unwrap_or_default();
                    self.set_typed_setting(s, val);
                }
                _ => {}
            }
            return;
        }
        match key.code {
            KeyCode::Up => st.selected = (st.selected + n - 1) % n,
            KeyCode::Down | KeyCode::Tab => st.selected = (st.selected + 1) % n,
            KeyCode::Esc | KeyCode::F(10) => self.popup = None,
            KeyCode::Enter if s.is_typed() => {
                st.editing = Some(match s {
                    Setting::Editor => self.config.editor.clone(),
                    Setting::LlmUrl => self.config.llm_url.clone(),
                    Setting::LlmModel => self.config.llm_model.clone(),
                    _ => String::new(),
                });
            }
            KeyCode::Enter | KeyCode::Right | KeyCode::Char(' ') => self.change_setting(s, 1),
            KeyCode::Left => self.change_setting(s, -1),
            _ => {}
        }
    }
}
