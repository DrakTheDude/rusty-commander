//! Installed applications, from freedesktop `.desktop` launchers (what a desktop menu shows),
//! not from the package database (thousands of libraries nobody "runs").
//!
//! F5 runs, F8 uninstalls through whatever owns the launcher: apt, flatpak or snap. Uninstall is
//! handed to the user's terminal so sudo asks for *their* password and apt shows *its* plan.

use std::collections::HashSet;
use std::fs;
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
            Origin::MacApp { system: true } => "system",
            Origin::MacApp { system: false } => "app",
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
        Origin::MacApp { .. } => bail!(
            "Uninstall macOS apps via Finder or Homebrew: {}",
            app.path.display()
        ),
    })
}

pub struct AppsProvider {
    apps: Vec<App>,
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

    fn app(&self, idx: usize) -> Result<&App> {
        self.apps.get(idx).context("nothing selected")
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
        format!("Applications ({})", self.apps.len())
    }

    fn columns(&self) -> Vec<Column> {
        vec![
            Column::new("Name", Constraint::Fill(1)),
            Column::new("Source", Constraint::Length(7)),
            Column::new("Category", Constraint::Length(11)),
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
        apps.sort_by_key(|a| a.entry.name.to_lowercase());
        self.items = apps
            .iter()
            .map(|a| Item {
                key: a.id.clone(),
                name: sanitize(&a.entry.name),
                cols: vec![
                    a.origin.label().into(),
                    sanitize(main_category(&a.entry.categories)),
                ],
                kind: if a.origin == Origin::User {
                    ItemKind::Dim
                } else {
                    ItemKind::App
                },
            })
            .collect();
        self.apps = apps;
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
                        categories: vec![category.to_string()],
                        terminal: false,
                    },
                    path,
                    origin,
                });
            }
        }
        apps.sort_by_key(|a| a.entry.name.to_lowercase());
        self.items = apps
            .iter()
            .map(|a| Item {
                key: a.id.clone(),
                name: sanitize(&a.entry.name),
                cols: vec![
                    a.origin.label().into(),
                    sanitize(main_category(&a.entry.categories)),
                ],
                kind: if matches!(a.origin, Origin::MacApp { system: true }) {
                    ItemKind::Dim
                } else {
                    ItemKind::App
                },
            })
            .collect();
        self.apps = apps;
        Ok(())
    }

    fn status(&self, idx: usize) -> String {
        let mut s = match self.apps.get(idx) {
            Some(a) if !a.entry.comment.is_empty() => sanitize(&a.entry.comment),
            Some(a) => sanitize(&a.id),
            None => "No applications found".into(),
        };
        if self.truncated {
            s.push_str(&format!("  [listing cut at {LISTING_CAP}]"));
        }
        s
    }

    fn activate(&mut self, idx: usize) -> Result<Nav> {
        if self.apps.is_empty() {
            return Ok(Nav::Stay);
        }
        self.run(idx).map(Nav::Outcome)
    }

    fn action(&self, key: u8, idx: usize) -> Option<ActionDef> {
        let app = self.apps.get(idx);
        let is_mac = app.is_some_and(|a| matches!(a.origin, Origin::MacApp { .. }));
        Some(match key {
            4 => ActionDef::new("Edit")
                .withheld_if(app.is_none(), "nothing selected")
                .withheld_if(is_mac, "macOS .app bundles cannot be edited as launchers"),
            5 => ActionDef::new("Run").withheld_if(app.is_none(), "nothing selected"),
            8 => ActionDef::new("Uninstall")
                .destructive()
                .withheld_if(
                    app.is_none_or(|a| a.origin == Origin::User),
                    "a user launcher is a file, not a package",
                )
                .withheld_if(is_mac, "uninstall macOS apps via Finder or Homebrew"),
            _ => return None,
        })
    }

    fn details(&self, idx: usize) -> Vec<(String, String)> {
        let Some(a) = self.apps.get(idx) else {
            return vec![];
        };
        vec![
            ("Name".into(), sanitize(&a.entry.name)),
            ("Comment".into(), sanitize(&a.entry.comment)),
            ("Exec".into(), sanitize(&a.entry.exec)),
            ("Terminal".into(), a.entry.terminal.to_string()),
            (
                "Categories".into(),
                sanitize(&a.entry.categories.join(", ")),
            ),
            ("Source".into(), a.origin.label().into()),
            ("Launcher".into(), sanitize(&a.path.display().to_string())),
        ]
    }

    fn extra_details(&self, idx: usize) -> Vec<(String, String)> {
        match self.apps.get(idx) {
            Some(a) if a.origin == Origin::System => {
                let pkg = owning_package(&a.path).unwrap_or_else(|| "(none found)".into());
                vec![("Package".into(), sanitize(&pkg))]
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
