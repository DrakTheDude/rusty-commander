//! User settings: `$XDG_CONFIG_HOME/rusty-commander/config.toml` (default `~/.config/…`).
//!
//! Rules this file keeps:
//! - Missing file: defaults, and nothing is written until a setting changes.
//! - Broken file: defaults for this session, a warning, and the file is **never** overwritten.
//!   Saving over it would destroy whatever the person was in the middle of editing.
//! - Keys we do not know (a newer version, a typo) are kept on save, not silently dropped.
//! - Saves are atomic: write a temp file, then rename over the old one.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Refresh {
    Fast,
    #[default]
    Normal,
    Slow,
    Off,
}

impl Refresh {
    pub const ALL: [Refresh; 4] = [Refresh::Fast, Refresh::Normal, Refresh::Slow, Refresh::Off];

    pub fn label(self) -> &'static str {
        match self {
            Refresh::Fast => "fast (1 s)",
            Refresh::Normal => "normal (per panel)",
            Refresh::Slow => "slow (10 s)",
            Refresh::Off => "off (Ctrl+R only)",
        }
    }

    /// The interval to use for a provider whose own preference is `native`.
    pub fn interval(self, native: Option<Duration>) -> Option<Duration> {
        let native = native?; // a provider that never auto-refreshes stays that way
        match self {
            Refresh::Fast => Some(native.min(Duration::from_secs(1))),
            Refresh::Normal => Some(native),
            Refresh::Slow => Some(native.max(Duration::from_secs(10))),
            Refresh::Off => None,
        }
    }
}

/// The headline bar when there is no news.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Headline {
    /// A scrolling ticker.
    #[default]
    Scroll,
    /// One item at a time, changing every few seconds: no motion.
    Still,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StartupView {
    #[default]
    Dashboard,
    Files,
}

impl StartupView {
    pub const ALL: [StartupView; 2] = [StartupView::Dashboard, StartupView::Files];

    pub fn label(self) -> &'static str {
        match self {
            StartupView::Dashboard => "dashboard (2.0 grid)",
            StartupView::Files => "files (dual panel)",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LayoutPref {
    #[default]
    Split,
    Detail,
    Full,
}

/// Terminal color and glyph rendering mode. `Auto` detects `$TERM`/`$COLORTERM`/locale.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DisplayMode {
    #[default]
    Auto,
    TrueColor,
    Color256,
    Ansi16,
    Ascii,
}

impl DisplayMode {
    pub const ALL: [DisplayMode; 5] = [
        DisplayMode::Auto,
        DisplayMode::TrueColor,
        DisplayMode::Color256,
        DisplayMode::Ansi16,
        DisplayMode::Ascii,
    ];

    pub fn label(self) -> &'static str {
        match self {
            DisplayMode::Auto => "auto",
            DisplayMode::TrueColor => "truecolor (24-bit)",
            DisplayMode::Color256 => "256-color",
            DisplayMode::Ansi16 => "16-color (console)",
            DisplayMode::Ascii => "ASCII (serial/minimal)",
        }
    }
}

/// Terminal visual polish mode: `Rich` enables TrueColor gradients, modal backdrop dimming,
/// drop shadows, zebra rows, and brief focus/modal transitions; `Flat` keeps crisp flat colors.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UiStyle {
    #[default]
    Rich,
    Flat,
}

impl UiStyle {
    pub const ALL: [UiStyle; 2] = [UiStyle::Rich, UiStyle::Flat];

    pub fn label(self) -> &'static str {
        match self {
            UiStyle::Rich => "rich (shadows & gradients)",
            UiStyle::Flat => "flat (classic)",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FileSort {
    #[default]
    Name,
    NameDesc,
    Size,
    Modified,
    Extension,
}

impl FileSort {
    pub const ALL: [FileSort; 5] = [
        FileSort::Name,
        FileSort::NameDesc,
        FileSort::Size,
        FileSort::Modified,
        FileSort::Extension,
    ];

    pub fn label(self) -> &'static str {
        match self {
            FileSort::Name => "name (A-Z)",
            FileSort::NameDesc => "name (Z-A)",
            FileSort::Size => "size (largest)",
            FileSort::Modified => "modified (newest)",
            FileSort::Extension => "extension",
        }
    }

    pub fn short(self) -> &'static str {
        match self {
            FileSort::Name => "name",
            FileSort::NameDesc => "name↓",
            FileSort::Size => "size",
            FileSort::Modified => "date",
            FileSort::Extension => "ext",
        }
    }
}

fn default_true() -> bool {
    true
}

/// Configuration for one external MCP server under `[mcp_servers.<name>]` in `config.toml`.
///
/// Transport is chosen by setting either `command` (stdio child process) or `url`
/// (Streamable HTTP / HTTPS JSON-RPC 2.0 endpoint).
///
/// Safety is fail-closed by default:
/// - `read_only = false` (default): every tool from this server opens Rusty's ephemeral
///   60 s human approval gate (`A` approves, `Enter` ignored).
/// - `read_only = true`: all tools from this server run automatically without gating.
/// - `read_only_tools = [...]`: allowlist specific tool names to run without gating while
///   keeping all other tools on the server gated.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct McpServerConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Stdio transport: executable path or name on `$PATH`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// Stdio transport: arguments passed to `command`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Stdio transport: extra env vars (`$VAR` values expand from the parent environment).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Streamable HTTP/HTTPS transport: full endpoint URL (e.g. `https://host/mcp`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Streamable HTTP/HTTPS transport: env var name holding the Bearer token (never store raw secrets).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    /// Allow all tools from this server to run without Rusty's approval gate (default: false).
    #[serde(default)]
    pub read_only: bool,
    /// Specific tool names on this server allowed to run without Rusty's approval gate.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub read_only_tools: Vec<String>,
}

impl Default for McpServerConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            command: None,
            args: Vec::new(),
            env: BTreeMap::new(),
            url: None,
            api_key_env: None,
            read_only: false,
            read_only_tools: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Command used to edit files. Empty means auto: $VISUAL, then $EDITOR, then nano.
    pub editor: String,
    /// Skin name: "rusty", "classic", "light", or "black" ("ubuntu"/"white"/"paper"/"noir"/"oled" alias).
    pub skin: String,
    /// Terminal color & glyph mode (auto, truecolor, color256, ansi16, ascii).
    pub display: DisplayMode,
    /// Visual polish level: `rich` (shadows, gradients, zebra, transitions) or `flat`.
    pub ui_style: UiStyle,
    /// Sort order for Files panels (Alt+S cycles live).
    pub file_sort: FileSort,
    /// Optional Vim navigation keys (`j/k/h/l/g/G/`) when the command line is empty.
    pub vim_keys: bool,
    pub layout: LayoutPref,
    /// Starting workspace when Restore session is off (or on first launch).
    #[serde(default)]
    pub startup_view: StartupView,
    /// Reopen last panels, folders, active side, and layout on startup.
    #[serde(default = "default_true")]
    pub restore_session: bool,
    pub refresh: Refresh,
    pub show_hidden: bool,
    /// Mouse clicks (⚙ button, later rows and keys). Costs plain drag-to-select in the
    /// terminal: with it on, select text with Shift+drag.
    pub mouse: bool,
    pub headline: Headline,
    /// F5/F6 open the "Copy X to:" dialog. Off: act at once; a name clash still asks.
    pub confirm_transfer: bool,
    /// Move F8 deletes in Files panels to XDG Trash (~/.local/share/Trash) instead of permanent unlink.
    pub use_trash: bool,
    /// OpenAI-compatible local LLM endpoint (e.g. llama-swap on :9292/v1 or Ollama on :11434/v1).
    pub llm_url: String,
    /// Model ID sent to the LLM endpoint (e.g. "qwen3.6-35b-a3b-nothink").
    pub llm_model: String,
    /// Name of the environment variable holding the LLM Bearer API key (never store raw secrets here).
    pub llm_api_key_env: String,
    /// Saved folder bookmarks (`Ctrl+B`).
    pub bookmarks: Vec<String>,
    /// External MCP servers (`[mcp_servers.<name>]`) exposed to the Agent under Rusty's safety gates.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub mcp_servers: BTreeMap<String, McpServerConfig>,
    /// Keys this version does not know, kept so a save does not delete them.
    #[serde(flatten)]
    pub other: toml::Table,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            editor: String::new(),
            skin: "rusty".into(),
            display: DisplayMode::Auto,
            ui_style: UiStyle::Rich,
            file_sort: FileSort::Name,
            vim_keys: false,
            layout: LayoutPref::Split,
            startup_view: StartupView::Dashboard,
            restore_session: true,
            refresh: Refresh::Normal,
            show_hidden: true,
            mouse: true,
            headline: Headline::Scroll,
            confirm_transfer: true,
            use_trash: false,
            llm_url: crate::llm::DEFAULT_LLM_URL.into(),
            llm_model: crate::llm::DEFAULT_LLM_MODEL.into(),
            llm_api_key_env: crate::llm::DEFAULT_API_KEY_ENV.into(),
            bookmarks: Vec::new(),
            mcp_servers: BTreeMap::new(),
            other: toml::Table::new(),
        }
    }
}

impl Config {
    /// The editor that will actually run, and where that choice came from.
    pub fn resolved_editor(&self) -> (String, &'static str) {
        if !self.editor.trim().is_empty() {
            return (self.editor.trim().to_string(), "settings");
        }
        for var in ["VISUAL", "EDITOR"] {
            if let Ok(v) = std::env::var(var)
                && !v.trim().is_empty()
            {
                return (
                    v,
                    if var == "VISUAL" {
                        "$VISUAL"
                    } else {
                        "$EDITOR"
                    },
                );
            }
        }
        ("nano".into(), "default")
    }
}

pub fn default_path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| "/".into())
                .join(".config")
        });
    base.join("rusty-commander").join("config.toml")
}

/// Where settings live, and whether we are allowed to write there.
pub struct Store {
    pub path: PathBuf,
    /// Set when the file exists but could not be read; saving is refused until fixed.
    pub broken: Option<String>,
}

impl Store {
    /// Load settings. Never fails: a problem becomes defaults plus `broken`.
    pub fn load(path: PathBuf) -> (Config, Store) {
        let text = match fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return (Config::default(), Store { path, broken: None });
            }
            Err(e) => {
                let why = format!("cannot read {}: {e}", path.display());
                return (
                    Config::default(),
                    Store {
                        path,
                        broken: Some(why),
                    },
                );
            }
        };
        match toml::from_str::<Config>(&text) {
            Ok(c) => (c, Store { path, broken: None }),
            Err(e) => {
                let first = e
                    .to_string()
                    .lines()
                    .next()
                    .unwrap_or("parse error")
                    .to_string();
                let why = format!("{} is not valid: {first}", path.display());
                (
                    Config::default(),
                    Store {
                        path,
                        broken: Some(why),
                    },
                )
            }
        }
    }

    pub fn save(&self, config: &Config) -> Result<()> {
        use std::io::Write;
        if let Some(why) = &self.broken {
            bail!("not saving over a file we could not read ({why}); fix or move it first");
        }
        let text = toml::to_string_pretty(config).context("serialise settings")?;
        let dir = self.path.parent().unwrap_or(Path::new("."));
        crate::audit::ensure_private_dir(dir, false)
            .with_context(|| format!("create {}", dir.display()))?;
        let (tmp, mut f) = crate::audit::create_private_file(dir, ".config.toml", ".tmp")
            .with_context(|| format!("create temp in {}", dir.display()))?;
        let body = format!("# rusty-commander settings (Ctrl+S to change)\n{text}");
        if let Err(e) = f.write_all(body.as_bytes()) {
            let _ = fs::remove_file(&tmp);
            return Err(e).with_context(|| format!("write {}", tmp.display()));
        }
        drop(f);
        if let Err(e) = fs::rename(&tmp, &self.path) {
            let _ = fs::remove_file(&tmp);
            return Err(e).with_context(|| format!("replace {}", self.path.display()));
        }
        Ok(())
    }
}

/// The app was called drax-commander until 1.1. Its folders (settings in XDG_CONFIG_HOME,
/// history and recent shares in XDG_STATE_HOME) move to the new name on first start, so nothing
/// set up before is lost. Only when the new folder does not exist yet; a failed move is left
/// alone (the defaults then apply, and the old folder is still there to move by hand).
pub fn move_old_folders() {
    let config_base = default_path()
        .parent()
        .and_then(|p| p.parent())
        .map(Path::to_path_buf);
    let state_base = crate::history::default_path()
        .parent()
        .and_then(|p| p.parent())
        .map(Path::to_path_buf);
    for base in [config_base, state_base].into_iter().flatten() {
        let _ = move_old_folder(&base);
    }
}

/// `base/drax-commander` → `base/rusty-commander`. Returns whether anything moved.
pub fn move_old_folder(base: &Path) -> std::io::Result<bool> {
    let (old, new) = (base.join("drax-commander"), base.join("rusty-commander"));
    if new.exists() || !old.is_dir() {
        return Ok(false);
    }
    fs::rename(&old, &new)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_old_names_folders_move_once_and_never_over_new_ones() {
        let d = tempfile::tempdir().unwrap();
        let old = d.path().join("drax-commander");
        fs::create_dir(&old).unwrap();
        fs::write(old.join("config.toml"), "skin = \"classic\"\n").unwrap();
        assert!(move_old_folder(d.path()).unwrap());
        assert_eq!(
            fs::read_to_string(d.path().join("rusty-commander/config.toml")).unwrap(),
            "skin = \"classic\"\n"
        );
        assert!(!old.exists());
        // A second old folder appearing later never overwrites the new one.
        fs::create_dir(&old).unwrap();
        assert!(!move_old_folder(d.path()).unwrap());
        assert!(old.exists() && d.path().join("rusty-commander/config.toml").exists());
    }

    #[test]
    fn missing_file_gives_defaults_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x/config.toml");
        let (c, store) = Store::load(path.clone());
        assert_eq!(c, Config::default());
        assert!(store.broken.is_none());
        assert!(!path.exists());
    }

    #[test]
    fn round_trip_keeps_unknown_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            "skin = \"classic\"\nfuture_thing = 42\n[plugins]\nx = true\n",
        )
        .unwrap();
        let (mut c, store) = Store::load(path.clone());
        assert_eq!(c.skin, "classic");
        assert!(c.show_hidden, "missing keys take defaults");
        c.refresh = Refresh::Slow;
        store.save(&c).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("future_thing = 42"), "{text}");
        assert!(text.contains("[plugins]"), "{text}");
        assert!(text.contains("refresh = \"slow\""), "{text}");
        let (again, _) = Store::load(path);
        assert_eq!(again, c);
    }

    #[test]
    fn a_broken_file_is_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let half_edited = "skin = \"classic\nmouse = tru";
        fs::write(&path, half_edited).unwrap();
        let (c, store) = Store::load(path.clone());
        assert_eq!(c, Config::default());
        assert!(store.broken.is_some());
        assert!(store.save(&c).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), half_edited);
    }

    #[test]
    fn refresh_scales_each_providers_own_interval() {
        let s = |n| Some(Duration::from_secs(n));
        assert_eq!(Refresh::Normal.interval(s(3)), s(3));
        assert_eq!(Refresh::Fast.interval(s(3)), s(1));
        assert_eq!(Refresh::Slow.interval(s(3)), s(10));
        assert_eq!(Refresh::Off.interval(s(3)), None);
        assert_eq!(
            Refresh::Fast.interval(None),
            None,
            "on-demand providers stay on demand"
        );
    }
}
