//! Find: a recursive search by name, run as a job, with results arriving in the panel live.
//!
//! The walk and the panel share one `FindShared`: the worker appends hits, the panel re-reads
//! them on every tick while the search runs. Leaving the panel stops the walk (Drop), so a
//! search nobody is looking at does not keep a disk busy.
//!
//! Rules: symlinks are listed but never followed (no loops), the walk stays on the starting
//! filesystem like `find -xdev` (no wandering into /proc, /mnt/c or a network share), and
//! unreadable folders are counted, not fatal.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use anyhow::{Result, bail};
use ratatui::layout::Constraint;

use super::files::fmt_time;
use super::{
    ActionCtx, ActionDef, Column, Item, ItemKind, JobSpec, LISTING_CAP, Nav, Outcome, Provider,
    Source, human_size, sanitize,
};
use crate::jobs::{JobCtx, JobEnd};

#[derive(Clone, Debug)]
pub struct Hit {
    pub path: PathBuf,
    pub is_dir: bool,
    pub is_link: bool,
    pub size: u64,
    pub mtime: Option<SystemTime>,
}

#[derive(Default)]
pub struct FindShared {
    hits: Mutex<Vec<Hit>>,
    dirs: AtomicU64,
    unreadable: AtomicU64,
    done: AtomicBool,
    /// Set when the panel goes away: the walk stops at the next entry.
    stop: AtomicBool,
    /// Reached LISTING_CAP hits.
    cut: AtomicBool,
}

/// Name matching: `*` and `?` make it a glob over the whole name; otherwise a substring.
/// Both ignore case, like the F10 filter.
pub fn name_matches(pattern: &str, name: &str) -> bool {
    let (p, n) = (pattern.to_lowercase(), name.to_lowercase());
    if p.contains(['*', '?']) {
        glob(
            &p.chars().collect::<Vec<_>>(),
            &n.chars().collect::<Vec<_>>(),
        )
    } else {
        n.contains(&p)
    }
}

/// Iterative wildcard match with one backtrack point: linear in practice, no recursion.
fn glob(p: &[char], n: &[char]) -> bool {
    let (mut pi, mut ni) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while ni < n.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == n[ni]) {
            pi += 1;
            ni += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some((pi, ni));
            pi += 1;
        } else if let Some((sp, sn)) = star {
            pi = sp + 1;
            ni = sn + 1;
            star = Some((sp, sn + 1));
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|c| *c == '*')
}

/// Sets `done` however the walk ends: finished, cancelled, failed or panicked.
struct DoneOnDrop(Arc<FindShared>);
impl Drop for DoneOnDrop {
    fn drop(&mut self) {
        self.0.done.store(true, Ordering::Relaxed);
    }
}

/// The walk itself. Returns the number of hits.
pub fn walk(root: &Path, pattern: &str, shared: &FindShared, ctx: &JobCtx) -> Result<usize> {
    let dev = fs::metadata(root)?.dev();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if shared.stop.load(Ordering::Relaxed) {
            bail!("stopped: the results panel was closed");
        }
        ctx.check()?;
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => {
                shared.unreadable.fetch_add(1, Ordering::Relaxed);
                continue;
            }
        };
        let n = shared.dirs.fetch_add(1, Ordering::Relaxed) + 1;
        if n.is_multiple_of(64) {
            ctx.progress(n, None);
        }
        let mut subdirs = Vec::new();
        // Name order within a folder, so results read like a listing, not like disk order.
        let mut entries: Vec<_> = entries.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            let ft = meta.file_type();
            if ft.is_dir() && meta.dev() == dev {
                subdirs.push(path.clone());
            }
            if name_matches(pattern, &entry.file_name().to_string_lossy()) {
                let mut hits = shared.hits.lock().unwrap_or_else(|e| e.into_inner());
                if hits.len() >= LISTING_CAP {
                    shared.cut.store(true, Ordering::Relaxed);
                    return Ok(hits.len());
                }
                hits.push(Hit {
                    path,
                    is_dir: ft.is_dir(),
                    is_link: ft.is_symlink(),
                    size: meta.len(),
                    mtime: meta.modified().ok(),
                });
            }
        }
        // Reverse so the stack pops them in name order: results read top-down, not shuffled.
        subdirs.sort();
        stack.extend(subdirs.into_iter().rev());
    }
    Ok(shared.hits.lock().map_or(0, |h| h.len()))
}

pub struct FindProvider {
    root: PathBuf,
    pattern: String,
    shared: Arc<FindShared>,
    hits: Vec<Hit>,
    items: Vec<Item>,
    editor: String,
}

impl FindProvider {
    /// The panel, and the job that fills it. The caller spawns the job.
    pub fn start(root: PathBuf, pattern: String) -> Result<(Self, JobSpec)> {
        let pattern = pattern.trim().to_string();
        if pattern.is_empty() {
            bail!("find what? type part of a name, or a pattern like *.rs");
        }
        if !root.is_dir() {
            bail!("{} is not a folder", root.display());
        }
        let shared = Arc::new(FindShared::default());
        let label = format!(
            "Find \"{}\" in {}",
            sanitize(&pattern),
            sanitize(&root.display().to_string())
        );
        let job = {
            let (shared, root, pattern) = (shared.clone(), root.clone(), pattern.clone());
            JobSpec::new(label, None, move |ctx| {
                let _done = DoneOnDrop(shared.clone());
                let n = walk(&root, &pattern, &shared, ctx)?;
                let dirs = shared.dirs.load(Ordering::Relaxed);
                let mut msg = format!(
                    "Find \"{}\": {n} found in {dirs} folders",
                    sanitize(&pattern)
                );
                let bad = shared.unreadable.load(Ordering::Relaxed);
                if bad > 0 {
                    msg.push_str(&format!(", {bad} unreadable"));
                }
                if shared.cut.load(Ordering::Relaxed) {
                    msg.push_str(&format!(" (stopped at {LISTING_CAP})"));
                }
                Ok(JobEnd::Done(msg))
            })
        };
        let p = Self {
            root,
            pattern,
            shared,
            hits: Vec::new(),
            items: Vec::new(),
            editor: super::default_editor(),
        };
        Ok((p, job))
    }

    fn hit(&self, idx: usize) -> Result<&Hit> {
        match self.hits.get(idx) {
            Some(h) => Ok(h),
            None => bail!("nothing selected"),
        }
    }

    fn relative(&self, p: &Path) -> String {
        let rel = p.strip_prefix(&self.root).unwrap_or(p);
        sanitize(&rel.display().to_string())
    }
}

impl Drop for FindProvider {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
    }
}

impl Provider for FindProvider {
    fn source(&self) -> Source {
        Source::Find
    }

    fn title(&self) -> String {
        let n = self.hits.len();
        let dirs = self.shared.dirs.load(Ordering::Relaxed);
        let state = if self.shared.done.load(Ordering::Relaxed) {
            format!("{n} found")
        } else {
            format!("{n} found, searching… {dirs} folders")
        };
        format!(
            "Find \"{}\" in {}: {state}",
            sanitize(&self.pattern),
            sanitize(&self.root.display().to_string())
        )
    }

    fn columns(&self) -> Vec<Column> {
        vec![
            Column::new("Path", Constraint::Fill(1)),
            Column::new("Size", Constraint::Length(9)).right(),
            Column::new("Date", Constraint::Length(8)),
        ]
    }

    fn items(&self) -> &[Item] {
        &self.items
    }

    fn refresh(&mut self) -> Result<()> {
        let hits = self
            .shared
            .hits
            .lock()
            .map(|h| h.clone())
            .unwrap_or_default();
        // Hits only ever get appended: build rows for the new ones.
        for h in &hits[self.items.len().min(hits.len())..] {
            let (date, _) = fmt_time(h.mtime);
            let mut name = self.relative(&h.path);
            if h.is_dir {
                name.push('/');
            }
            self.items.push(Item {
                key: h.path.display().to_string(),
                name,
                cols: vec![
                    if h.is_dir {
                        "folder".into()
                    } else {
                        human_size(h.size)
                    },
                    date,
                ],
                kind: if h.is_dir {
                    ItemKind::Dir
                } else if h.is_link {
                    ItemKind::Link
                } else {
                    ItemKind::File
                },
            });
        }
        self.hits = hits;
        Ok(())
    }

    fn status(&self, idx: usize) -> String {
        match self.hits.get(idx) {
            Some(_) => "Enter: show in Files · F4 edit · Backspace: back to the folder".into(),
            None if self.shared.done.load(Ordering::Relaxed) => "Nothing found.".into(),
            None => "Searching…".into(),
        }
    }

    /// A folder opens; a file opens its folder with the cursor on it.
    fn activate(&mut self, idx: usize) -> Result<Nav> {
        let h = self.hit(idx)?;
        if h.is_dir && !h.is_link {
            return Ok(Nav::OpenFiles {
                dir: h.path.clone(),
                select: None,
            });
        }
        Ok(Nav::OpenFiles {
            dir: h.path.parent().unwrap_or(&self.root).to_path_buf(),
            select: h.path.file_name().map(|n| n.to_string_lossy().into_owned()),
        })
    }

    fn back(&mut self) -> Result<Nav> {
        Ok(Nav::OpenFiles {
            dir: self.root.clone(),
            select: None,
        })
    }

    fn action(&self, key: u8, idx: usize) -> Option<ActionDef> {
        let h = self.hits.get(idx);
        match key {
            4 => Some(
                ActionDef::new("Edit")
                    .withheld_if(h.is_none(), "nothing selected")
                    .withheld_if(h.is_some_and(|h| h.is_dir), "a folder; Enter opens it"),
            ),
            _ => None,
        }
    }

    fn perform(&mut self, key: u8, idx: usize, _ctx: &ActionCtx) -> Result<Outcome> {
        match key {
            4 => {
                let h = self.hit(idx)?;
                if !h.path.exists() {
                    bail!("{} is gone", self.relative(&h.path));
                }
                Ok(Outcome::RunInTerminal(super::edit_in_terminal(
                    &self.editor,
                    &h.path,
                )))
            }
            _ => bail!("F{key} does nothing here"),
        }
    }

    fn details(&self, idx: usize) -> Vec<(String, String)> {
        let Some(h) = self.hits.get(idx) else {
            return vec![];
        };
        let (date, time) = fmt_time(h.mtime);
        vec![
            ("Path".into(), sanitize(&h.path.display().to_string())),
            (
                "Size".into(),
                if h.is_dir {
                    "folder".into()
                } else {
                    format!("{} bytes", h.size)
                },
            ),
            ("Modified".into(), format!("{date} {time}")),
        ]
    }

    fn configure(&mut self, config: &crate::config::Config) -> bool {
        self.editor = config.resolved_editor().0;
        false
    }

    fn streaming(&self) -> bool {
        !self.shared.done.load(Ordering::Relaxed)
    }

    fn refresh_every(&self) -> Option<Duration> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_match_by_substring_or_glob_ignoring_case() {
        assert!(name_matches("read", "README.md"));
        assert!(name_matches("*.RS", "main.rs"));
        assert!(!name_matches("*.rs", "main.rs.bak"));
        assert!(name_matches("a?c", "abc"));
        assert!(!name_matches("a?c", "ac"));
        assert!(name_matches("*a*b*", "xxaYYbzz"));
        assert!(!name_matches("x", "abc"));
    }

    #[test]
    fn walk_finds_nested_names_and_never_follows_links() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        fs::create_dir_all(d.join("a/b")).unwrap();
        fs::write(d.join("a/b/target.txt"), "x").unwrap();
        fs::write(d.join("other.txt"), "x").unwrap();
        // A loop: following it would never end.
        std::os::unix::fs::symlink(d, d.join("a/loop")).unwrap();
        let shared = FindShared::default();
        let n = walk(d, "target", &shared, &JobCtx::detached(None)).unwrap();
        assert_eq!(n, 1);
        let hits = shared.hits.lock().unwrap();
        assert_eq!(hits[0].path, d.join("a/b/target.txt"));
    }

    #[test]
    fn closing_the_panel_stops_the_walk() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        let shared = FindShared::default();
        shared.stop.store(true, Ordering::Relaxed);
        let err = walk(dir.path(), "x", &shared, &JobCtx::detached(None)).unwrap_err();
        assert!(err.to_string().contains("closed"), "{err}");
    }
}
