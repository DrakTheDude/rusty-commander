//! The copy/move dialog (F5/F6), Norton Commander style: "Copy X to: [target]", with the
//! target editable. It guards against the wrong *plan*, which is what goes wrong with copy and
//! move: the wrong destination, or a name already taken.
//!
//! - The target starts as the other panel's folder. A folder keeps the item's name; any other
//!   path is the new name (copy as, rename on move). Relative paths start from this panel.
//! - Several marked items: the target must be a folder, and each keeps its name.
//! - Something already there is never replaced silently. One item: both sides (size, date,
//!   which is newer) and Overwrite / Rename / Skip. Several: which names are taken, and
//!   Overwrite those / Skip those / Cancel. Folders are never merged.
//! - With the "Confirm copy/move" setting off, F5/F6 act at once, and only a name clash asks.

use std::path::{Path, PathBuf};

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::app::{App, Popup};
use crate::provider::{ActionCtx, sanitize};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Conflict {
    pub src: PathBuf,
    pub dst: PathBuf,
    /// "1.2 KB  20.11.26 14:02" for what is there, and for what would replace it.
    pub there: String,
    pub this: String,
    /// "newer", "older" or "same age": this item compared with what is there.
    pub age: &'static str,
    /// File over file only. Folders are never merged.
    pub can_overwrite: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Transfer {
    pub side: usize,
    /// The items' keys: their raw names in the folder.
    pub items: Vec<String>,
    pub srcs: Vec<PathBuf>,
    pub key: u8,
    pub verb: &'static str,
    /// The source panel's folder: where a relative target starts.
    pub base: PathBuf,
    pub target: String,
    /// Names already taken at the destination; empty while the target is being typed.
    pub conflicts: Vec<Conflict>,
    pub error: Option<String>,
}

fn describe(p: &Path) -> (String, Option<std::time::SystemTime>, bool) {
    match std::fs::symlink_metadata(p) {
        Ok(m) => {
            let (d, t) = crate::provider::files::fmt_time(m.modified().ok());
            let size = if m.is_dir() {
                "folder".to_string()
            } else {
                crate::jobs::human_bytes(m.len())
            };
            (format!("{size:>9}  {d} {t}"), m.modified().ok(), m.is_dir())
        }
        Err(e) => (e.to_string(), None, false),
    }
}

/// What is at `dst`, compared with `src`, which would go there.
pub fn conflict_at(src: &Path, dst: PathBuf) -> Conflict {
    let (there, t_there, there_dir) = describe(&dst);
    let (this, t_this, this_dir) = describe(src);
    let age = match (t_this, t_there) {
        (Some(a), Some(b)) if a > b => "newer",
        (Some(a), Some(b)) if a < b => "older",
        _ => "same age",
    };
    Conflict {
        src: src.to_path_buf(),
        dst,
        there,
        this,
        age,
        can_overwrite: !there_dir && !this_dir,
    }
}

impl Transfer {
    pub fn single(&self) -> bool {
        self.items.len() == 1
    }

    /// Where each item would land. Errors are for the person to fix in the dialog.
    pub fn resolve(&self) -> Result<Vec<PathBuf>, String> {
        let raw = self.target.trim();
        if raw.is_empty() {
            return Err("type a folder or a new name".into());
        }
        let expanded = match raw.strip_prefix('~') {
            Some(rest) if rest.is_empty() || rest.starts_with('/') => {
                let Some(home) = std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .filter(|p| !p.as_os_str().is_empty())
                else {
                    return Err("HOME is not set; type a full path".into());
                };
                home.join(rest.trim_start_matches('/'))
            }
            _ => PathBuf::from(raw),
        };
        let path = crate::tools::resolve_path(&expanded.to_string_lossy(), &self.base);
        if path.is_dir() {
            return self
                .srcs
                .iter()
                .map(|s| s.file_name().map(|n| path.join(n)).ok_or("no name".into()))
                .collect();
        }
        if !self.single() {
            return Err(format!(
                "{} items need a folder to go into; {} is not one",
                self.items.len(),
                sanitize(raw)
            ));
        }
        if raw.ends_with('/') {
            return Err(format!("there is no folder {}", sanitize(raw)));
        }
        let parent = path.parent().unwrap_or(Path::new("/"));
        if !parent.is_dir() {
            return Err(format!(
                "there is no folder {}",
                sanitize(&parent.display().to_string())
            ));
        }
        Ok(vec![path])
    }

    /// The names already taken among `dests`.
    fn clashes(&self, dests: &[PathBuf]) -> Vec<Conflict> {
        self.srcs
            .iter()
            .zip(dests)
            .filter(|(_, d)| std::fs::symlink_metadata(d).is_ok())
            .map(|(s, d)| conflict_at(s, d.clone()))
            .collect()
    }

    /// A free name next to `dst`: `notes (1).txt`, `notes (2).txt`, …
    pub fn free_name(dst: &Path) -> PathBuf {
        let stem = dst
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let ext = dst
            .extension()
            .map(|e| format!(".{}", e.to_string_lossy()))
            .unwrap_or_default();
        (1..)
            .map(|n| dst.with_file_name(format!("{stem} ({n}){ext}")))
            .find(|p| std::fs::symlink_metadata(p).is_err())
            .expect("an unused name")
    }

    /// "a.txt", or "3 items".
    pub fn what(&self) -> String {
        match self.items.as_slice() {
            [one] => sanitize(one),
            many => format!("{} items", many.len()),
        }
    }
}

impl App {
    /// F5/F6 on the cursor row (`idxs` of one) or on every marked row.
    pub fn start_transfer(&mut self, side: usize, idxs: &[usize], key: u8, verb: &'static str) {
        let panel = &self.panels[side];
        let Some(base) = panel.provider.current_dir().map(Path::to_path_buf) else {
            return;
        };
        let items: Vec<String> = idxs
            .iter()
            .filter_map(|&i| panel.provider.items().get(i).map(|it| it.key.clone()))
            .collect();
        if items.is_empty() {
            return;
        }
        let other = self.panels[1 - side]
            .provider
            .current_dir()
            .map(Path::to_path_buf)
            .unwrap_or_default();
        let mut target = other.display().to_string();
        if !target.ends_with('/') {
            target.push('/');
        }
        let mut t = Transfer {
            side,
            srcs: items.iter().map(|i| base.join(i)).collect(),
            items,
            key,
            verb,
            base,
            target,
            conflicts: Vec::new(),
            error: None,
        };
        if !self.config.confirm_transfer {
            // No dialog unless a name is taken or destination matches source.
            match t.resolve() {
                Ok(dests)
                    if dests.iter().zip(&t.srcs).any(|(d, s)| {
                        crate::tools::resolve_path(&d.to_string_lossy(), &t.base)
                            == crate::tools::resolve_path(&s.to_string_lossy(), &t.base)
                    }) =>
                {
                    t.error = Some("that is where it already is".into());
                }
                Ok(dests) => {
                    t.conflicts = t.clashes(&dests);
                    if t.conflicts.is_empty() {
                        return self.finish_transfer(&t, &dests, false, &[]);
                    }
                }
                Err(e) => t.error = Some(e),
            }
        }
        self.popup = Some(Popup::Transfer(t));
    }

    pub fn transfer_key(&mut self, key: KeyEvent) {
        let Some(Popup::Transfer(t)) = &mut self.popup else {
            return;
        };
        if !t.conflicts.is_empty() {
            let all_overwritable = t.conflicts.iter().all(|c| c.can_overwrite);
            let t2 = t.clone();
            match key.code {
                KeyCode::Char('o' | 'O') if all_overwritable => match t2.resolve() {
                    Ok(dests) if !dests.is_empty() => {
                        self.popup = None;
                        self.finish_transfer(&t2, &dests, true, &[]);
                    }
                    Ok(_) => {
                        t.error = Some("destination disappeared".into());
                        t.conflicts.clear();
                    }
                    Err(e) => {
                        t.error = Some(e);
                        t.conflicts.clear();
                    }
                },
                KeyCode::Char('r' | 'R') if t.single() => {
                    t.target = Transfer::free_name(&t.conflicts[0].dst)
                        .display()
                        .to_string();
                    t.conflicts.clear();
                    t.error = None;
                }
                KeyCode::Char('s' | 'S') if !t.single() => {
                    // Skip the clashing ones, do the rest.
                    let skip: Vec<PathBuf> = t2.conflicts.iter().map(|c| c.src.clone()).collect();
                    if skip.len() == t2.srcs.len() {
                        self.popup = None;
                        self.verdict("Skipped them all: every name was taken", false);
                    } else {
                        match t2.resolve() {
                            Ok(dests) if !dests.is_empty() => {
                                self.popup = None;
                                self.finish_transfer(&t2, &dests, false, &skip);
                            }
                            Ok(_) => {
                                t.error = Some("destination disappeared".into());
                                t.conflicts.clear();
                            }
                            Err(e) => {
                                t.error = Some(e);
                                t.conflicts.clear();
                            }
                        }
                    }
                }
                KeyCode::Char('s' | 'S') | KeyCode::Char('c' | 'C') | KeyCode::Esc => {
                    self.popup = None;
                    self.verdict(format!("Skipped {}", t2.what()), false);
                }
                _ => {}
            }
            return;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => self.popup = None,
            KeyCode::Char('u' | 'U') if ctrl => t.target.clear(),
            KeyCode::Char('v' | 'V') if ctrl => self.paste_from_clipboard(),
            KeyCode::Char(c) if !ctrl => {
                t.target.push(c);
                t.error = None;
            }
            KeyCode::Backspace => {
                t.target.pop();
                t.error = None;
            }
            KeyCode::Enter => match t.resolve() {
                Err(e) => t.error = Some(e),
                Ok(dests)
                    if dests.iter().zip(&t.srcs).any(|(d, s)| {
                        crate::tools::resolve_path(&d.to_string_lossy(), &t.base)
                            == crate::tools::resolve_path(&s.to_string_lossy(), &t.base)
                    }) =>
                {
                    t.error = Some("that is where it already is".into())
                }
                Ok(dests) => {
                    t.conflicts = t.clashes(&dests);
                    if t.conflicts.is_empty() {
                        let t = t.clone();
                        self.popup = None;
                        self.finish_transfer(&t, &dests, false, &[]);
                    }
                }
            },
            _ => {}
        }
    }

    /// Hand the chosen destination to the provider. Items are found again by key: the
    /// listing may have changed while the dialog was open. `skip`: sources left out.
    fn finish_transfer(
        &mut self,
        t: &Transfer,
        dests: &[PathBuf],
        overwrite: bool,
        skip: &[PathBuf],
    ) {
        let panel = &self.panels[t.side];
        let mut idxs = Vec::new();
        for (item, src) in t.items.iter().zip(&t.srcs) {
            if skip.contains(src) {
                continue;
            }
            match panel.index_of(item) {
                Some(i) => idxs.push(i),
                None => {
                    self.message_error(format!("{} is gone", sanitize(item)));
                    return;
                }
            }
        }
        let r = if t.single() {
            let dst = &dests[0];
            let ctx = ActionCtx {
                target_dir: dst.parent(),
                input: None,
                dest: Some(dst),
                overwrite,
            };
            self.panels[t.side].provider.perform(t.key, idxs[0], &ctx)
        } else {
            // Every item lands in the same folder under its own name.
            let ctx = ActionCtx {
                target_dir: dests.first().and_then(|d| d.parent()),
                input: None,
                dest: None,
                overwrite,
            };
            self.panels[t.side]
                .provider
                .perform_many(t.key, &idxs, &ctx)
        };
        if r.is_ok() {
            self.panels[t.side].marks.clear();
        }
        self.land(t.side, r);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(base: &Path, srcs: &[&str], target: &str) -> Transfer {
        Transfer {
            side: 0,
            items: srcs.iter().map(|s| s.to_string()).collect(),
            srcs: srcs.iter().map(|s| base.join(s)).collect(),
            key: 5,
            verb: "Copy",
            base: base.to_path_buf(),
            target: target.into(),
            conflicts: Vec::new(),
            error: None,
        }
    }

    #[test]
    fn a_folder_keeps_the_name_a_path_renames() {
        let d = tempfile::tempdir().unwrap();
        let b = d.path();
        std::fs::create_dir(b.join("dst")).unwrap();
        std::fs::write(b.join("a.txt"), "x").unwrap();
        let into = format!("{}/dst", b.display());
        assert_eq!(
            t(b, &["a.txt"], &into).resolve(),
            Ok(vec![b.join("dst/a.txt")])
        );
        assert_eq!(
            t(b, &["a.txt"], "dst").resolve(),
            Ok(vec![b.join("dst/a.txt")]),
            "relative"
        );
        assert_eq!(
            t(b, &["a.txt"], "dst/b.txt").resolve(),
            Ok(vec![b.join("dst/b.txt")])
        );
        assert!(
            t(b, &["a.txt"], "nope/b.txt").resolve().is_err(),
            "no such folder"
        );
        assert!(t(b, &["a.txt"], "nope/").resolve().is_err());
    }

    #[test]
    fn several_items_need_a_folder_and_keep_their_names() {
        let d = tempfile::tempdir().unwrap();
        let b = d.path();
        std::fs::create_dir(b.join("dst")).unwrap();
        let many = t(b, &["a", "b"], "dst");
        assert_eq!(many.resolve(), Ok(vec![b.join("dst/a"), b.join("dst/b")]));
        assert!(
            t(b, &["a", "b"], "dst/new-name").resolve().is_err(),
            "no renaming many"
        );
        assert_eq!(many.what(), "2 items");
    }

    #[test]
    fn free_names_count_up() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("notes.txt");
        std::fs::write(&f, "x").unwrap();
        assert_eq!(Transfer::free_name(&f), d.path().join("notes (1).txt"));
        std::fs::write(d.path().join("notes (1).txt"), "x").unwrap();
        assert_eq!(Transfer::free_name(&f), d.path().join("notes (2).txt"));
    }

    #[test]
    fn folders_are_never_offered_for_overwrite() {
        let d = tempfile::tempdir().unwrap();
        let b = d.path();
        std::fs::create_dir_all(b.join("x/a")).unwrap();
        std::fs::create_dir(b.join("a")).unwrap();
        let c = conflict_at(&b.join("a"), b.join("x/a"));
        assert!(!c.can_overwrite);
    }
}
