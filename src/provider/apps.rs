//! Installed applications: freedesktop `.desktop` launchers (Linux), macOS `.app` bundles,
//! `cargo install` crates (`~/.cargo/.crates2.json`), and explicitly installed Homebrew formulae
//! (macOS), grouped with `░▒▓ … ▓▒░` dividers.
//!
//! F5 runs, F8 uninstalls through whatever owns the app: apt, flatpak, snap, cargo, brew, or
//! direct `.app` bundle removal. Uninstall is handed to the user's terminal so sudo asks for
//! *their* password and the package manager shows *its* plan.

use std::collections::HashSet;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use ratatui::layout::Constraint;

use super::{
    ActionCtx, ActionDef, Column, Item, ItemKind, LISTING_CAP, Nav, Outcome, Provider, Source,
    TerminalRun, sanitize, shell_quote,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub enum Origin {
    /// A system launcher; the owning .deb is looked up with dpkg on demand.
    System,
    Flatpak {
        user: bool,
    },
    Snap,
    /// ~/.local/share/applications: a launcher file, not a package.
    User,
    /// Rust crate installed via `cargo install` (from `$CARGO_HOME/.crates2.json`).
    Cargo,
    /// Explicitly installed Homebrew formula (from `/opt/homebrew/Cellar` or `/usr/local/Cellar`).
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Homebrew,
    /// macOS `.app` bundle (from `/Applications`, `/System/Applications`, or `~/Applications`).
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    MacApp {
        system: bool,
    },
}

impl Origin {
    fn label(self) -> &'static str {
        match self {
            Origin::System => "deb",
            Origin::Flatpak { .. } => "flatpak",
            Origin::Snap => "snap",
            Origin::User => "user",
            Origin::Cargo => "cargo",
            Origin::Homebrew => "brew",
            Origin::MacApp { system: true } => "system",
            Origin::MacApp { system: false } => "app",
        }
    }

    fn group(self) -> (u8, &'static str) {
        match self {
            Origin::MacApp { system: false }
            | Origin::User
            | Origin::Flatpak { .. }
            | Origin::Snap => (0, "User Apps"),
            Origin::Cargo => (1, "Cargo Crates"),
            Origin::Homebrew => (2, "Homebrew"),
            Origin::MacApp { system: true } | Origin::System => (3, "System Apps"),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct DesktopEntry {
    pub name: String,
    pub exec: String,
    pub comment: String,
    pub categories: Vec<String>,
    pub terminal: bool,
}

#[derive(Clone, Debug)]
pub struct App {
    /// Desktop file id: the file name, e.g. `firefox_firefox.desktop`.
    pub id: String,
    pub path: PathBuf,
    pub origin: Origin,
    pub entry: DesktopEntry,
}

/// Parse the `[Desktop Entry]` group. Returns `None` for anything a menu would not show.
pub fn parse_desktop(text: &str) -> Option<DesktopEntry> {
    let mut in_main = false;
    let mut e = DesktopEntry::default();
    let mut is_app = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_main = line == "[Desktop Entry]";
            continue;
        }
        if !in_main || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let (k, v) = (k.trim(), v.trim());
        match k {
            "Type" => is_app = v == "Application",
            "Name" => e.name = v.to_string(),
            "Exec" => e.exec = v.to_string(),
            "Comment" => e.comment = v.to_string(),
            "Terminal" => e.terminal = v == "true",
            "Categories" => {
                e.categories = v
                    .split(';')
                    .filter(|c| !c.is_empty())
                    .map(String::from)
                    .collect()
            }
            "NoDisplay" | "Hidden" if v == "true" => return None,
            _ => {}
        }
    }
    (is_app && !e.name.is_empty() && !e.exec.is_empty()).then_some(e)
}

/// Strip the desktop-entry field codes (%f, %U, …) we have no file arguments for.
pub fn clean_exec(exec: &str) -> String {
    let mut out = String::with_capacity(exec.len());
    let mut chars = exec.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        if let Some('%') = chars.next() {
            out.push('%')
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn data_home() -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home.join(".local/share"))
}

/// Make (or reuse) the person's own copy of a launcher in `user_dir`. Returns the copy's
/// path and whether this call created it. A user copy with the same id overrides the system
/// launcher (earlier XDG dirs win), so this is how a packaged launcher gets changed.
pub fn prepare_copy(src: &Path, user_dir: &Path, id: &str) -> Result<(PathBuf, bool)> {
    let dest = user_dir.join(id);
    if dest.exists() {
        return Ok((dest, false));
    }
    std::fs::create_dir_all(user_dir).with_context(|| format!("create {}", user_dir.display()))?;
    std::fs::copy(src, &dest).with_context(|| format!("copy to {}", dest.display()))?;
    Ok((dest, true))
}

/// After the editor: a copy nobody changed is removed again. Left behind, it would freeze the
/// launcher at today's version and hide every later package update.
pub fn settle_copy(src: &Path, dest: &Path, created: bool, name: &str) -> Result<String> {
    let Ok(now) = std::fs::read(dest) else {
        bail!("{name}: your copy {} is gone", dest.display());
    };
    if created && std::fs::read(src).is_ok_and(|orig| orig == now) {
        std::fs::remove_file(dest).with_context(|| format!("remove {}", dest.display()))?;
        return Ok(format!("{name}: no change; copy removed"));
    }
    // Same id, earlier directory: a copy that no longer parses still wins, and the app
    // vanishes from every menu. Say so instead of "saved".
    if parse_desktop(&String::from_utf8_lossy(&now)).is_none() {
        bail!(
            "{name}: {} is no longer a valid launcher and hides the app; fix or delete it",
            dest.display()
        );
    }
    Ok(format!(
        "{name}: saved {}; it overrides the system launcher (delete it to go back)",
        dest.display()
    ))
}

#[cfg(not(target_os = "macos"))]
fn search_dirs() -> Vec<(PathBuf, Origin)> {
    let data_home = data_home();
    let data_dirs = std::env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());

    // Earlier directories win for the same desktop id, as in the spec.
    let mut dirs = vec![(data_home.join("applications"), Origin::User)];
    for d in data_dirs.split(':').filter(|d| !d.is_empty()) {
        let p = PathBuf::from(d).join("applications");
        let origin = classify(&p);
        dirs.push((p, origin));
    }
    for (p, o) in [
        (
            data_home.join("flatpak/exports/share/applications"),
            Origin::Flatpak { user: true },
        ),
        (
            "/var/lib/flatpak/exports/share/applications".into(),
            Origin::Flatpak { user: false },
        ),
        ("/var/lib/snapd/desktop/applications".into(), Origin::Snap),
    ] {
        if !dirs.iter().any(|(d, _)| *d == p) {
            dirs.push((p, o));
        }
    }
    dirs
}

/// XDG_DATA_DIRS usually already contains the flatpak and snap export dirs.
#[cfg(not(target_os = "macos"))]
fn classify(p: &Path) -> Origin {
    let s = p.to_string_lossy();
    if s.contains("/flatpak/exports/") {
        Origin::Flatpak {
            user: !s.starts_with("/var/"),
        }
    } else if s.contains("/snapd/desktop/") {
        Origin::Snap
    } else {
        Origin::System
    }
}

/// `dpkg-query -S` prints `pkg[:arch][, pkg2]: /path`, plus `diversion by …` lines.
/// Some launchers are symlinks made by a postinst script (byobu); dpkg only knows the target.
pub fn owning_package(path: &Path) -> Option<String> {
    dpkg_owner(path).or_else(|| dpkg_owner(&path.canonicalize().ok()?))
}

fn dpkg_owner(path: &Path) -> Option<String> {
    let out = Command::new("dpkg-query")
        .arg("-S")
        .arg(path)
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_dpkg_s(&String::from_utf8_lossy(&out.stdout))
}

pub fn parse_dpkg_s(stdout: &str) -> Option<String> {
    stdout
        .lines()
        .find(|l| !l.starts_with("diversion"))
        .and_then(|l| l.split_once(": "))
        .and_then(|(pkgs, _)| pkgs.split(", ").next())
        .map(|p| p.split(':').next().unwrap_or(p).to_string())
}

/// The first category that says what the app is for, not which toolkit drew it.
pub fn main_category(cats: &[String]) -> &str {
    const TOOLKITS: [&str; 6] = ["GNOME", "GTK", "KDE", "Qt", "XFCE", "X-GNOME-Utilities"];
    cats.iter()
        .find(|c| !TOOLKITS.contains(&c.as_str()))
        .or(cats.first())
        .map_or("", String::as_str)
}

fn cargo_home() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        return Some(p);
    }
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .map(|h| h.join(".cargo"))
}

/// Parse `$CARGO_HOME/.crates2.json` into `Origin::Cargo` application entries.
pub fn parse_cargo_crates2(json_text: &str, bin_dir: &Path) -> Vec<App> {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(json_text) else {
        return Vec::new();
    };
    let Some(installs) = val.get("installs").and_then(|v| v.as_object()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (spec, meta) in installs {
        let mut parts = spec.split_whitespace();
        let Some(crate_name) = parts.next() else {
            continue;
        };
        let version = parts.next().unwrap_or("");
        let bins: Vec<String> = meta
            .get("bins")
            .and_then(|b| b.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        let primary_bin = bins
            .iter()
            .find(|b| b.as_str() == crate_name)
            .or_else(|| bins.first())
            .cloned()
            .unwrap_or_else(|| crate_name.to_string());
        let bin_path = bin_dir.join(&primary_bin);
        let ver_tag = if version.is_empty() {
            "CLI".to_string()
        } else {
            format!("v{version}")
        };
        let comment = if bins.is_empty() {
            format!("cargo crate {crate_name} {ver_tag}")
        } else {
            format!("cargo {ver_tag} · bins: {}", bins.join(", "))
        };
        out.push(App {
            id: crate_name.to_string(),
            path: bin_path.clone(),
            origin: Origin::Cargo,
            entry: DesktopEntry {
                name: crate_name.to_string(),
                exec: shell_quote(&bin_path.display().to_string()),
                comment,
                categories: vec![ver_tag],
                terminal: true,
            },
        });
    }
    out
}

fn discover_cargo_apps() -> Vec<App> {
    let Some(home) = cargo_home() else {
        return Vec::new();
    };
    let crates_file = home.join(".crates2.json");
    let Ok(text) = fs::read_to_string(&crates_file) else {
        return Vec::new();
    };
    parse_cargo_crates2(&text, &home.join("bin"))
}

/// Discover explicitly installed (`installed_on_request: true`) Homebrew formulae from a Cellar dir.
#[cfg(any(target_os = "macos", test))]
pub fn discover_homebrew_cellar(cellar: &Path) -> Vec<App> {
    let Ok(rd) = fs::read_dir(cellar) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for pkg_entry in rd.flatten() {
        let pkg_dir = pkg_entry.path();
        if !pkg_dir.is_dir() {
            continue;
        }
        let formula = pkg_entry.file_name().to_string_lossy().into_owned();
        let Ok(vers) = fs::read_dir(&pkg_dir) else {
            continue;
        };
        // Pick the newest version directory that has `installed_on_request: true`.
        let mut ver_dirs: Vec<PathBuf> = vers
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        ver_dirs.sort();
        let Some(ver_dir) = ver_dirs.into_iter().rev().find(|v| {
            fs::read_to_string(v.join("INSTALL_RECEIPT.json"))
                .ok()
                .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
                .and_then(|j| j.get("installed_on_request").and_then(|b| b.as_bool()))
                .unwrap_or(false)
        }) else {
            continue;
        };
        let version = ver_dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        let mut bins: Vec<String> = fs::read_dir(ver_dir.join("bin"))
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        bins.sort();
        let primary_bin = bins
            .iter()
            .find(|b| b.as_str() == formula)
            .or_else(|| (bins.len() == 1).then(|| &bins[0]))
            .map(|b| ver_dir.join("bin").join(b));
        let exec = primary_bin
            .as_ref()
            .map(|p| shell_quote(&p.display().to_string()))
            .unwrap_or_default();
        let ver_tag = if version.is_empty() {
            "brew".to_string()
        } else {
            format!("v{version}")
        };
        let comment = if bins.is_empty() {
            format!("Homebrew formula {formula} {ver_tag}")
        } else {
            format!("Homebrew {ver_tag} · bins: {}", bins.join(", "))
        };
        out.push(App {
            id: formula.clone(),
            path: ver_dir,
            origin: Origin::Homebrew,
            entry: DesktopEntry {
                name: formula,
                exec,
                comment,
                categories: vec![ver_tag],
                terminal: true,
            },
        });
    }
    out
}

#[cfg(target_os = "macos")]
fn discover_homebrew_apps() -> Vec<App> {
    for cellar in ["/opt/homebrew/Cellar", "/usr/local/Cellar"] {
        let p = Path::new(cellar);
        if p.is_dir() {
            return discover_homebrew_cellar(p);
        }
    }
    Vec::new()
}

/// If a macOS `.app` bundle was installed via Homebrew Cask, return the cask token.
#[cfg(target_os = "macos")]
fn homebrew_cask_owner(app_path: &Path) -> Option<String> {
    let app_file = app_path.file_name()?.to_str()?;
    for root in ["/opt/homebrew/Caskroom", "/usr/local/Caskroom"] {
        let Ok(casks) = fs::read_dir(root) else {
            continue;
        };
        for cask_entry in casks.flatten() {
            let cask_dir = cask_entry.path();
            if !cask_dir.is_dir() {
                continue;
            }
            let Ok(vers) = fs::read_dir(&cask_dir) else {
                continue;
            };
            for ver in vers.flatten() {
                let vp = ver.path();
                if vp.join(app_file).exists() {
                    return Some(cask_entry.file_name().to_string_lossy().into_owned());
                }
            }
        }
    }
    None
}

#[cfg(target_os = "macos")]
fn mac_app_info_plist(app_path: &Path) -> Vec<(String, String)> {
    let plist = app_path.join("Contents/Info.plist");
    if !plist.is_file() {
        return Vec::new();
    }
    let Ok(out) = crate::caps::output_within(
        Command::new("/usr/bin/plutil").args([
            "-convert",
            "json",
            "-o",
            "-",
            &plist.display().to_string(),
        ]),
        std::time::Duration::from_secs(2),
    ) else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(&out.stdout) else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    if let Some(v) = val.get("CFBundleShortVersionString").and_then(|v| v.as_str())
        && !v.is_empty()
    {
        rows.push(("Version".into(), sanitize(v)));
    }
    if let Some(id) = val.get("CFBundleIdentifier").and_then(|v| v.as_str())
        && !id.is_empty()
    {
        rows.push(("Bundle ID".into(), sanitize(id)));
    }
    rows
}

/// Group apps into `User Apps`, `Cargo Crates`, `Homebrew`, and `System Apps` with
/// `░▒▓ Group (N) ▓▒░` dividers (matching Processes, Services, Containers, and Performance).
fn build_grouped_apps(mut apps: Vec<App>) -> (Vec<Option<App>>, Vec<Item>) {
    apps.sort_by(|a, b| {
        a.origin
            .group()
            .0
            .cmp(&b.origin.group().0)
            .then_with(|| a.entry.name.to_lowercase().cmp(&b.entry.name.to_lowercase()))
            .then_with(|| a.id.cmp(&b.id))
    });

    let mut counts: std::collections::HashMap<u8, usize> = std::collections::HashMap::new();
    for a in &apps {
        *counts.entry(a.origin.group().0).or_insert(0) += 1;
    }

    let mut grouped_apps: Vec<Option<App>> = Vec::with_capacity(apps.len() + 4);
    let mut items: Vec<Item> = Vec::with_capacity(apps.len() + 4);
    let mut last_group: Option<u8> = None;

    for a in apps {
        let (rank, label) = a.origin.group();
        if last_group != Some(rank) {
            last_group = Some(rank);
            let n = counts.get(&rank).copied().unwrap_or(0);
            grouped_apps.push(None);
            items.push(Item {
                key: format!("__hdr_app_{rank}__"),
                name: format!("░▒▓ {label} ({n}) ▓▒░"),
                cols: vec![String::new(), String::new()],
                kind: ItemKind::Header,
            });
        }
        let kind = match a.origin {
            Origin::User | Origin::MacApp { system: true } => ItemKind::Dim,
            _ => ItemKind::App,
        };
        items.push(Item {
            key: format!("{}:{}", a.origin.label(), a.id),
            name: sanitize(&a.entry.name),
            cols: vec![
                a.origin.label().into(),
                sanitize(main_category(&a.entry.categories)),
            ],
            kind,
        });
        grouped_apps.push(Some(a));
    }

    (grouped_apps, items)
}

fn uninstall_command(app: &App) -> Result<String> {
    let stem = app.id.trim_end_matches(".desktop");
    Ok(match app.origin {
        Origin::System => {
            let pkg = owning_package(&app.path)
                .with_context(|| format!("no package owns {}", app.path.display()))?;
            format!("sudo apt remove {}", shell_quote(&pkg))
        }
        Origin::Flatpak { user } => {
            format!(
                "flatpak uninstall {}{}",
                if user { "--user " } else { "" },
                shell_quote(stem)
            )
        }
        Origin::Snap => {
            let snap = stem.split('_').next().unwrap_or(stem);
            format!("sudo snap remove {}", shell_quote(snap))
        }
        Origin::User => bail!(
            "{} is a user launcher, not a package: {}",
            sanitize(&app.entry.name),
            app.path.display()
        ),
        Origin::Cargo => format!("cargo uninstall {}", shell_quote(&app.id)),
        Origin::Homebrew => format!("brew uninstall {}", shell_quote(&app.id)),
        Origin::MacApp { system: true } => bail!(
            "{} is a SIP-protected macOS system app",
            sanitize(&app.entry.name)
        ),
        Origin::MacApp { system: false } => {
            if app.path.extension().and_then(|e| e.to_str()) != Some("app")
                || app.path.starts_with("/System")
            {
                bail!("refusing to remove non-user app path: {}", app.path.display());
            }
            #[cfg(target_os = "macos")]
            if let Some(cask) = homebrew_cask_owner(&app.path) {
                return Ok(format!("brew uninstall --cask {}", shell_quote(&cask)));
            }
            let quoted = shell_quote(&app.path.display().to_string());
            // SAFETY: geteuid has no preconditions and cannot fail.
            let euid = unsafe { libc::geteuid() };
            let owned_by_other = fs::symlink_metadata(&app.path)
                .map(|m| m.uid() != euid)
                .unwrap_or(false);
            if euid != 0 && owned_by_other {
                format!("sudo rm -rf {quoted}")
            } else {
                format!("rm -rf {quoted}")
            }
        }
    })
}

pub struct AppsProvider {
    apps: Vec<Option<App>>,
    items: Vec<Item>,
    truncated: bool,
    editor: String,
}

impl AppsProvider {
    pub fn new() -> Result<Self> {
        let mut p = Self {
            apps: vec![],
            items: vec![],
            truncated: false,
            editor: super::default_editor(),
        };
        p.refresh()?;
        Ok(p)
    }

    pub fn app_count(&self) -> usize {
        self.apps.iter().flatten().count()
    }

    fn app(&self, idx: usize) -> Result<&App> {
        self.apps
            .get(idx)
            .and_then(|a| a.as_ref())
            .context("nothing selected")
    }

    fn run(&self, idx: usize) -> Result<Outcome> {
        let app = self.app(idx)?;
        if matches!(app.origin, Origin::MacApp { .. }) {
            let status = Command::new("open")
                .arg("-a")
                .arg(&app.path)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .context("launch with open -a")?;
            if !status.success() {
                bail!(
                    "launch failed ({status}): {}",
                    sanitize(&app.path.display().to_string())
                );
            }
            return Ok(Outcome::Done(format!(
                "Opened {}",
                sanitize(&app.entry.name)
            )));
        }
        let cmd = clean_exec(&app.entry.exec);
        if cmd.is_empty() {
            bail!(
                "{} has no single runnable binary; run its tools from the terminal",
                sanitize(&app.entry.name)
            );
        }
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| "/".into());
        if app.entry.terminal {
            return Ok(Outcome::RunInTerminal(TerminalRun::new(cmd, home)));
        }
        // setsid -f: own session, detached; closing this terminal does not take the app with it,
        // and setsid returns at once so there is no child left to reap.
        let status = Command::new("setsid")
            .args(["-f", "sh", "-c", &cmd])
            .current_dir(&home)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .context("launch with setsid")?;
        if !status.success() {
            bail!("launch failed ({status}): {}", sanitize(&cmd));
        }
        Ok(Outcome::Done(format!(
            "Started {}",
            sanitize(&app.entry.name)
        )))
    }
}

impl Provider for AppsProvider {
    fn source(&self) -> Source {
        Source::Apps
    }

    fn title(&self) -> String {
        format!("Applications ({})", self.app_count())
    }

    fn columns(&self) -> Vec<Column> {
        vec![
            Column::new("Name", Constraint::Fill(1)),
            Column::new("Source", Constraint::Length(7)),
            Column::new("Cat / Ver", Constraint::Length(11)),
        ]
    }

    fn items(&self) -> &[Item] {
        &self.items
    }

    #[cfg(not(target_os = "macos"))]
    fn refresh(&mut self) -> Result<()> {
        let mut seen = HashSet::new();
        let mut apps = Vec::new();
        self.truncated = false;
        'dirs: for (dir, origin) in search_dirs() {
            let Ok(rd) = fs::read_dir(&dir) else { continue };
            for de in rd.flatten() {
                let id = de.file_name().to_string_lossy().into_owned();
                if !id.ends_with(".desktop") || seen.contains(&id) {
                    continue;
                }
                // Even a hidden entry claims its id: a user file with Hidden=true hides the
                // system launcher of the same name.
                seen.insert(id.clone());
                let Ok(text) = fs::read_to_string(de.path()) else {
                    continue;
                };
                let Some(entry) = parse_desktop(&text) else {
                    continue;
                };
                if apps.len() >= LISTING_CAP {
                    self.truncated = true;
                    break 'dirs;
                }
                apps.push(App {
                    id,
                    path: de.path(),
                    origin,
                    entry,
                });
            }
        }
        for c in discover_cargo_apps() {
            if apps.len() >= LISTING_CAP {
                self.truncated = true;
                break;
            }
            apps.push(c);
        }
        let (grouped, items) = build_grouped_apps(apps);
        self.apps = grouped;
        self.items = items;
        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn refresh(&mut self) -> Result<()> {
        let mut seen = HashSet::new();
        let mut apps = Vec::new();
        self.truncated = false;
        let home_apps = std::env::var_os("HOME")
            .map(PathBuf::from)
            .map(|h| h.join("Applications"));
        let mut dirs: Vec<(PathBuf, Origin, &'static str)> = vec![
            (
                PathBuf::from("/Applications"),
                Origin::MacApp { system: false },
                "Application",
            ),
            (
                PathBuf::from("/Applications/Utilities"),
                Origin::MacApp { system: false },
                "Utility",
            ),
            (
                PathBuf::from("/System/Applications"),
                Origin::MacApp { system: true },
                "System",
            ),
            (
                PathBuf::from("/System/Applications/Utilities"),
                Origin::MacApp { system: true },
                "Utility",
            ),
        ];
        if let Some(ha) = home_apps {
            dirs.insert(0, (ha, Origin::MacApp { system: false }, "User"));
        }
        'dirs: for (dir, origin, category) in dirs {
            let Ok(rd) = fs::read_dir(&dir) else { continue };
            for de in rd.flatten() {
                let file_name = de.file_name().to_string_lossy().into_owned();
                let Some(stem) = file_name.strip_suffix(".app") else {
                    continue;
                };
                if stem.is_empty() || !seen.insert(stem.to_lowercase()) {
                    continue;
                }
                let name = stem.to_string();
                let path = de.path();
                if !path.is_dir() {
                    continue;
                }
                // Detect symlinks into /System (e.g. /Applications/Safari.app -> /System/Cryptexes/...).
                let is_system_target = fs::canonicalize(&path)
                    .map(|p| p.starts_with("/System"))
                    .unwrap_or(false);
                let resolved_origin = if is_system_target {
                    Origin::MacApp { system: true }
                } else {
                    origin
                };
                let resolved_cat = if is_system_target { "System" } else { category };
                if apps.len() >= LISTING_CAP {
                    self.truncated = true;
                    break 'dirs;
                }
                apps.push(App {
                    id: file_name,
                    entry: DesktopEntry {
                        name,
                        exec: format!("open -a {}", shell_quote(&path.display().to_string())),
                        comment: path.display().to_string(),
                        categories: vec![resolved_cat.to_string()],
                        terminal: false,
                    },
                    path,
                    origin: resolved_origin,
                });
            }
        }
        for c in discover_cargo_apps() {
            if apps.len() >= LISTING_CAP {
                self.truncated = true;
                break;
            }
            apps.push(c);
        }
        for b in discover_homebrew_apps() {
            if apps.len() >= LISTING_CAP {
                self.truncated = true;
                break;
            }
            apps.push(b);
        }
        let (grouped, items) = build_grouped_apps(apps);
        self.apps = grouped;
        self.items = items;
        Ok(())
    }

    fn status(&self, idx: usize) -> String {
        let mut s = match self.apps.get(idx).and_then(|a| a.as_ref()) {
            Some(a) if !a.entry.comment.is_empty() => sanitize(&a.entry.comment),
            Some(a) => sanitize(&a.id),
            None => {
                if self.app_count() == 0 {
                    "No applications found".into()
                } else {
                    String::new()
                }
            }
        };
        if self.truncated {
            s.push_str(&format!("  [listing cut at {LISTING_CAP}]"));
        }
        s
    }

    fn activate(&mut self, idx: usize) -> Result<Nav> {
        if self.apps.get(idx).and_then(|a| a.as_ref()).is_none() {
            return Ok(Nav::Stay);
        }
        self.run(idx).map(Nav::Outcome)
    }

    fn action(&self, key: u8, idx: usize) -> Option<ActionDef> {
        let app = self.apps.get(idx).and_then(|a| a.as_ref());
        let non_desktop = app.is_some_and(|a| {
            matches!(
                a.origin,
                Origin::MacApp { .. } | Origin::Cargo | Origin::Homebrew
            )
        });
        let mac_system = app.is_some_and(|a| matches!(a.origin, Origin::MacApp { system: true }));
        let no_run_cmd = app.is_some_and(|a| a.entry.exec.is_empty());
        Some(match key {
            4 => ActionDef::new("Edit")
                .withheld_if(app.is_none(), "nothing selected")
                .withheld_if(
                    non_desktop,
                    "only freedesktop .desktop launchers can be edited",
                ),
            5 => ActionDef::new("Run")
                .withheld_if(app.is_none(), "nothing selected")
                .withheld_if(no_run_cmd, "no single runnable binary; run from terminal"),
            8 => ActionDef::new("Uninstall")
                .destructive()
                .withheld_if(app.is_none(), "nothing selected")
                .withheld_if(
                    app.is_some_and(|a| a.origin == Origin::User),
                    "a user launcher is a file, not a package",
                )
                .withheld_if(mac_system, "SIP-protected macOS system app"),
            _ => return None,
        })
    }

    fn details(&self, idx: usize) -> Vec<(String, String)> {
        let Some(a) = self.apps.get(idx).and_then(|a| a.as_ref()) else {
            return vec![];
        };
        let path_label = match a.origin {
            Origin::Cargo => "Binary",
            Origin::Homebrew => "Cellar",
            Origin::MacApp { .. } => "Bundle",
            _ => "Launcher",
        };
        vec![
            ("Name".into(), sanitize(&a.entry.name)),
            ("Comment".into(), sanitize(&a.entry.comment)),
            ("Exec".into(), sanitize(&a.entry.exec)),
            ("Terminal".into(), a.entry.terminal.to_string()),
            (
                "Cat / Ver".into(),
                sanitize(&a.entry.categories.join(", ")),
            ),
            ("Source".into(), a.origin.label().into()),
            (path_label.into(), sanitize(&a.path.display().to_string())),
        ]
    }

    fn extra_details(&self, idx: usize) -> Vec<(String, String)> {
        match self.apps.get(idx).and_then(|a| a.as_ref()) {
            Some(a) if a.origin == Origin::System => {
                let pkg = owning_package(&a.path).unwrap_or_else(|| "(none found)".into());
                vec![("Package".into(), sanitize(&pkg))]
            }
            #[cfg(target_os = "macos")]
            Some(a) if matches!(a.origin, Origin::MacApp { .. }) => {
                let mut rows = mac_app_info_plist(&a.path);
                if let Some(cask) = homebrew_cask_owner(&a.path) {
                    rows.push(("Homebrew Cask".into(), sanitize(&cask)));
                }
                rows
            }
            _ => vec![],
        }
    }

    fn configure(&mut self, config: &crate::config::Config) -> bool {
        self.editor = config.resolved_editor().0;
        false
    }

    fn perform(&mut self, key: u8, idx: usize, _ctx: &ActionCtx) -> Result<Outcome> {
        match key {
            4 => {
                let a = self.app(idx)?;
                let (src, name) = (a.path.clone(), sanitize(&a.entry.name));
                if !src.exists() {
                    bail!("{name}: {} is gone (Ctrl+R re-reads)", src.display());
                }
                let user_dir = data_home().join("applications");
                // A user launcher is edited in place; anything else through a copy.
                let (dest, created) = if a.origin == Origin::User {
                    (src.clone(), false)
                } else {
                    prepare_copy(&src, &user_dir, &a.id)?
                };
                let cmd = format!(
                    "{} {}",
                    self.editor,
                    shell_quote(&dest.display().to_string())
                );
                let verify: crate::provider::Verify =
                    Box::new(move || settle_copy(&src, &dest, created, &name));
                Ok(Outcome::RunInTerminal(
                    TerminalRun::new(cmd, user_dir).verify(verify).full_screen(),
                ))
            }
            5 => self.run(idx),
            8 => {
                let a = self.app(idx)?;
                let cmd = uninstall_command(a)?;
                let (name, path) = (sanitize(&a.entry.name), a.path.clone());
                let home = std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .unwrap_or_default();
                // Proof of an uninstall is absence: the launcher must be gone.
                let verify: crate::provider::Verify = Box::new(move || {
                    if path.exists() {
                        bail!(
                            "{name} is still installed ({} is still there)",
                            path.display()
                        )
                    }
                    Ok(format!("{name} uninstalled"))
                });
                Ok(Outcome::RunInTerminal(
                    TerminalRun::new(cmd, home).verify(verify),
                ))
            }
            _ => bail!("F{key} does nothing here"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The launcher the .deb installs must be one this panel (and app menus) shows.
    #[test]
    fn our_own_launcher_is_a_visible_terminal_app() {
        let e = parse_desktop(include_str!("../../packaging/rusty-commander.desktop"))
            .expect("shown, not hidden");
        assert_eq!(e.name, "rusty-commander");
        assert_eq!(e.exec, "rusty-commander");
        assert!(e.terminal, "a TUI needs a terminal to open in");
        assert_eq!(main_category(&e.categories), "System");
    }

    #[test]
    fn an_unchanged_copy_is_removed_and_a_changed_one_kept() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("sys/x.desktop");
        fs::create_dir_all(src.parent().unwrap()).unwrap();
        fs::write(&src, "[Desktop Entry]\nType=Application\nName=X\nExec=x\n").unwrap();
        let user = dir.path().join("user/applications");

        let (dest, created) = prepare_copy(&src, &user, "x.desktop").unwrap();
        assert!(created && dest.exists());
        let v = settle_copy(&src, &dest, created, "X").unwrap();
        assert!(v.contains("copy removed"), "{v}");
        assert!(
            !dest.exists(),
            "an untouched copy would hide package updates"
        );

        let (dest, created) = prepare_copy(&src, &user, "x.desktop").unwrap();
        fs::write(
            &dest,
            "[Desktop Entry]\nType=Application\nName=Mine\nExec=x\n",
        )
        .unwrap();
        let v = settle_copy(&src, &dest, created, "X").unwrap();
        assert!(v.contains("saved"), "{v}");
        assert!(dest.exists());

        // Saved, but broken: it would hide the app, so that is an error, not "saved".
        fs::write(&dest, "Comment=oops\n").unwrap();
        let err = settle_copy(&src, &dest, false, "X").unwrap_err();
        assert!(
            format!("{err}").contains("no longer a valid launcher"),
            "{err}"
        );

        // A copy the person already had is never removed, even if it matches.
        fs::write(&dest, fs::read(&src).unwrap()).unwrap();
        let (again, created) = prepare_copy(&src, &user, "x.desktop").unwrap();
        assert_eq!((again.as_path(), created), (dest.as_path(), false));
        settle_copy(&src, &dest, created, "X").unwrap();
        assert!(dest.exists());
    }

    #[test]
    fn parses_an_application_and_skips_hidden_ones() {
        let text = "[Desktop Entry]\nType=Application\nName=Editor\nName[de]=Bearbeiter\n\
                    Exec=edit %F --new\nTerminal=false\nCategories=Utility;TextEditor;\n\
                    [Desktop Action new]\nName=Should not win\nExec=nope\n";
        let e = parse_desktop(text).unwrap();
        assert_eq!(e.name, "Editor");
        assert_eq!(e.exec, "edit %F --new");
        assert_eq!(e.categories, ["Utility", "TextEditor"]);
        assert!(parse_desktop(&format!("{text}\n")).is_some());
        assert!(
            parse_desktop("[Desktop Entry]\nType=Application\nName=X\nExec=x\nNoDisplay=true")
                .is_none()
        );
        assert!(parse_desktop("[Desktop Entry]\nType=Link\nName=X\nExec=x").is_none());
    }

    #[test]
    fn exec_field_codes_are_stripped_and_percent_kept() {
        assert_eq!(clean_exec("firefox %u"), "firefox");
        assert_eq!(clean_exec("sh -c 'echo 100%%' %F"), "sh -c 'echo 100%'");
    }

    #[test]
    fn dpkg_search_output_names_the_first_package() {
        assert_eq!(
            parse_dpkg_s("gedit: /usr/share/applications/gedit.desktop\n").as_deref(),
            Some("gedit")
        );
        assert_eq!(
            parse_dpkg_s("libfoo:amd64, foo-data: /x\n").as_deref(),
            Some("libfoo")
        );
        assert_eq!(
            parse_dpkg_s("diversion by bar from: /x\ndiversion by bar to: /y\nbaz: /x\n")
                .as_deref(),
            Some("baz")
        );
    }

    #[test]
    fn uninstall_commands_by_origin() {
        let mk = |id: &str, origin| App {
            id: id.into(),
            path: PathBuf::from("/nonexistent").join(id),
            origin,
            entry: DesktopEntry {
                name: "X".into(),
                ..Default::default()
            },
        };
        assert_eq!(
            uninstall_command(&mk("firefox_firefox.desktop", Origin::Snap)).unwrap(),
            "sudo snap remove 'firefox'"
        );
        assert_eq!(
            uninstall_command(&mk("org.gimp.GIMP.desktop", Origin::Flatpak { user: true }))
                .unwrap(),
            "flatpak uninstall --user 'org.gimp.GIMP'"
        );
        assert!(uninstall_command(&mk("mine.desktop", Origin::User)).is_err());
        assert_eq!(
            uninstall_command(&mk("rusty-commander", Origin::Cargo)).unwrap(),
            "cargo uninstall 'rusty-commander'"
        );
        assert_eq!(
            uninstall_command(&mk("gh", Origin::Homebrew)).unwrap(),
            "brew uninstall 'gh'"
        );
        assert!(
            uninstall_command(&mk("Safari.app", Origin::MacApp { system: true })).is_err(),
            "SIP system apps cannot be uninstalled"
        );
        let user_mac = App {
            id: "RustyTestExample.app".into(),
            path: PathBuf::from("/Applications/RustyTestExample.app"),
            origin: Origin::MacApp { system: false },
            entry: DesktopEntry {
                name: "RustyTestExample".into(),
                ..Default::default()
            },
        };
        assert_eq!(
            uninstall_command(&user_mac).unwrap(),
            "rm -rf '/Applications/RustyTestExample.app'"
        );
    }

    #[test]
    fn parses_cargo_crates2_homebrew_cellar_and_groups_with_dividers() {
        let crates_json = r#"{"installs":{"rusty-commander 2.0.8 (registry+https://github.com/rust-lang/crates.io-index)":{"bins":["rusty-commander"]}}}"#;
        let cargo_apps = parse_cargo_crates2(crates_json, Path::new("/home/u/.cargo/bin"));
        assert_eq!(cargo_apps.len(), 1);
        assert_eq!(cargo_apps[0].id, "rusty-commander");
        assert_eq!(cargo_apps[0].origin, Origin::Cargo);
        assert_eq!(cargo_apps[0].entry.categories, vec!["v2.0.8"]);
        assert!(cargo_apps[0].entry.terminal);

        let tmp = tempfile::tempdir().unwrap();
        let gh_dir = tmp.path().join("gh/2.108.0");
        fs::create_dir_all(gh_dir.join("bin")).unwrap();
        fs::write(gh_dir.join("bin/gh"), "").unwrap();
        fs::write(
            gh_dir.join("INSTALL_RECEIPT.json"),
            r#"{"installed_on_request":true}"#,
        )
        .unwrap();
        let dep_dir = tmp.path().join("openssl/4.1.1");
        fs::create_dir_all(&dep_dir).unwrap();
        fs::write(
            dep_dir.join("INSTALL_RECEIPT.json"),
            r#"{"installed_on_request":false}"#,
        )
        .unwrap();
        let brew_apps = discover_homebrew_cellar(tmp.path());
        assert_eq!(brew_apps.len(), 1, "dependencies are filtered out");
        assert_eq!(brew_apps[0].id, "gh");
        assert_eq!(brew_apps[0].entry.categories, vec!["v2.108.0"]);

        let mut all = Vec::new();
        all.push(App {
            id: "Safari.app".into(),
            path: PathBuf::from("/System/Applications/Safari.app"),
            origin: Origin::MacApp { system: true },
            entry: DesktopEntry {
                name: "Safari".into(),
                ..Default::default()
            },
        });
        all.extend(cargo_apps);
        all.extend(brew_apps);
        all.push(App {
            id: "Bitwarden.app".into(),
            path: PathBuf::from("/Applications/Bitwarden.app"),
            origin: Origin::MacApp { system: false },
            entry: DesktopEntry {
                name: "Bitwarden".into(),
                ..Default::default()
            },
        });

        let (grouped, items) = build_grouped_apps(all);
        let headers: Vec<&str> = items
            .iter()
            .filter(|i| i.kind == ItemKind::Header)
            .map(|i| i.name.as_str())
            .collect();
        assert_eq!(
            headers,
            vec![
                "░▒▓ User Apps (1) ▓▒░",
                "░▒▓ Cargo Crates (1) ▓▒░",
                "░▒▓ Homebrew (1) ▓▒░",
                "░▒▓ System Apps (1) ▓▒░",
            ]
        );
        assert_eq!(grouped.iter().flatten().count(), 4);
    }
}

#[cfg(test)]
mod category_tests {
    use super::main_category;

    #[test]
    fn toolkit_names_are_not_categories() {
        let v = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(main_category(&v(&["GNOME", "GTK", "Utility"])), "Utility");
        assert_eq!(main_category(&v(&["GTK"])), "GTK");
        assert_eq!(main_category(&[]), "");
    }
}
