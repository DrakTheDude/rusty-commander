//! The classic panel: a folder listing with copy, move, mkdir and delete.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::time::SystemTime;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Local};
use ratatui::layout::Constraint;

use crate::jobs::{JobCtx, JobEnd, human_bytes, human_duration};

use super::{
    ActionCtx, ActionDef, Column, Item, ItemKind, JobSpec, LISTING_CAP, Nav, Outcome, Provider,
    Source, human_size, sanitize,
};

struct Entry {
    name: String,
    path: PathBuf,
    is_up: bool,
    /// Resolved through symlinks: a link to a folder is entered like a folder.
    is_dir: bool,
    /// The entry itself is a symlink (lstat). Deleting it removes the link, never the target.
    is_link: bool,
    size: u64,
    mode: u32,
    mtime: Option<SystemTime>,
    /// Size, mode and date are read. On a slow mount they arrive later, from a background
    /// reader; until then the row shows `…`.
    known: bool,
}

/// Size, mode and date for one entry, from the background reader.
struct Details {
    name: String,
    is_dir: bool,
    size: u64,
    mode: u32,
    mtime: Option<SystemTime>,
}

/// The background reader of a slow folder's details. Dropped (and stopped) when the listing
/// is read again or the panel goes away.
struct Loader {
    rx: Receiver<Details>,
    stop: Arc<AtomicBool>,
    total: usize,
    done: usize,
}

impl Drop for Loader {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

pub struct FilesProvider {
    cwd: PathBuf,
    entries: Vec<Entry>,
    items: Vec<Item>,
    truncated: bool,
    show_hidden: bool,
    sort: crate::config::FileSort,
    editor: String,
    /// The folder is on a network or WSL drive mount: every stat is a round trip, so details
    /// load in the background and there is no timed auto-refresh.
    slow: bool,
    /// Tests only: pretend the folder is (or is not) slow.
    slow_override: Option<bool>,
    loader: Option<Loader>,
}

/// Filesystems where a stat is a network round trip (statfs f_type): 9p (WSL drives and
/// shares), CIFS/SMB, NFS, FUSE (GVfs, sshfs).
fn is_slow_fs(dir: &Path) -> bool {
    const SLOW: [i64; 6] = [
        0x0102_1997,
        0xFF53_4D42,
        0xFE53_4D42,
        0x517B,
        0x6969,
        0x6573_5546,
    ];
    let Ok(c) = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes()) else {
        return false;
    };
    let mut s: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c` is a valid C string and `s` a writable statfs for the call's duration.
    if unsafe { libc::statfs(c.as_ptr(), &mut s) } != 0 {
        return false;
    }
    SLOW.contains(&(s.f_type as i64))
}

impl FilesProvider {
    pub fn new(dir: impl Into<PathBuf>) -> Result<Self> {
        let mut p = Self {
            cwd: dir.into(),
            entries: vec![],
            items: vec![],
            truncated: false,
            show_hidden: true,
            sort: crate::config::FileSort::Name,
            editor: super::default_editor(),
            slow: false,
            slow_override: None,
            loader: None,
        };
        p.refresh()?;
        Ok(p)
    }

    /// Tests: treat this folder as slow (or not) whatever it really is.
    #[cfg(test)]
    pub fn force_slow(&mut self, slow: bool) {
        self.slow_override = Some(slow);
    }

    /// Read size, mode and date of every entry not known yet, on a thread, a few at a time.
    fn start_loader(&mut self) {
        let todo: Vec<(String, PathBuf)> = self
            .entries
            .iter()
            .filter(|e| !e.known && !e.is_up)
            .map(|e| (e.name.clone(), e.path.clone()))
            .collect();
        if todo.is_empty() {
            return;
        }
        let (tx, rx) = channel();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        self.loader = Some(Loader {
            rx,
            stop,
            total: todo.len(),
            done: 0,
        });
        std::thread::spawn(move || {
            for (name, path) in todo {
                if flag.load(Ordering::Relaxed) {
                    return;
                }
                let m = fs::metadata(&path).ok();
                let d = Details {
                    name,
                    is_dir: m.as_ref().is_some_and(|m| m.is_dir()),
                    size: m.as_ref().map_or(0, |m| m.len()),
                    mode: m.as_ref().map_or(0, |m| m.permissions().mode()),
                    mtime: m.as_ref().and_then(|m| m.modified().ok()),
                };
                if tx.send(d).is_err() {
                    return;
                }
            }
        });
    }

    fn rebuild_items(&mut self) {
        self.items = self
            .entries
            .iter()
            .map(|e| {
                let (date, time) = if e.known || e.is_up {
                    fmt_time(e.mtime)
                } else {
                    ("…".into(), "…".into())
                };
                let (size, kind) = if e.is_up {
                    ("►UP--DIR◄".to_string(), ItemKind::Up)
                } else if e.is_dir {
                    ("►SUB-DIR◄".to_string(), ItemKind::Dir)
                } else if !e.known {
                    ("…".to_string(), ItemKind::File)
                } else if e.is_link {
                    (human_size(e.size), ItemKind::Link)
                } else if e.mode & 0o111 != 0 {
                    (human_size(e.size), ItemKind::Exec)
                } else {
                    (human_size(e.size), ItemKind::File)
                };
                Item {
                    key: e.name.clone(),
                    name: sanitize(&e.name),
                    cols: vec![size, date, time],
                    kind,
                }
            })
            .collect();
    }

    fn position_of(&self, name: &str) -> usize {
        self.entries
            .iter()
            .position(|e| e.name == name)
            .unwrap_or(0)
    }

    /// Change folder; on failure (permission denied) stay where we were.
    fn enter_dir(&mut self, dir: PathBuf, select: Option<String>) -> Result<Nav> {
        let old = std::mem::replace(&mut self.cwd, dir);
        if let Err(e) = self.refresh() {
            self.cwd = old;
            self.refresh().ok();
            return Err(e);
        }
        Ok(Nav::Moved(
            select.map(|n| self.position_of(&n)).unwrap_or(0),
        ))
    }

    fn selected(&self, idx: usize) -> Result<&Entry> {
        match self.entries.get(idx) {
            Some(e) if !e.is_up => Ok(e),
            _ => bail!("nothing selected"),
        }
    }
}

fn read_entry(path: PathBuf, name: String) -> Entry {
    let lmeta = fs::symlink_metadata(&path).ok();
    let is_link = lmeta.as_ref().is_some_and(|m| m.file_type().is_symlink());
    // Follow the link for display; a broken link keeps its own lstat data.
    let meta = fs::metadata(&path).ok().or(lmeta);
    Entry {
        name,
        path,
        is_up: false,
        is_dir: meta.as_ref().is_some_and(|m| m.is_dir()),
        is_link,
        size: meta.as_ref().map_or(0, |m| m.len()),
        mode: meta.as_ref().map_or(0, |m| m.permissions().mode()),
        mtime: meta.as_ref().and_then(|m| m.modified().ok()),
        known: true,
    }
}

/// An entry from the directory listing alone: name and type (d_type), no stat. Links are
/// still read in full: there are few, and whether one leads to a folder matters at once.
fn quick_entry(de: &fs::DirEntry, name: String) -> Entry {
    match de.file_type() {
        Ok(ft) if !ft.is_symlink() => Entry {
            name,
            path: de.path(),
            is_up: false,
            is_dir: ft.is_dir(),
            is_link: false,
            size: 0,
            mode: 0,
            mtime: None,
            known: false,
        },
        _ => read_entry(de.path(), name),
    }
}

pub(crate) fn fmt_time(t: Option<SystemTime>) -> (String, String) {
    match t {
        Some(t) => {
            let dt: DateTime<Local> = t.into();
            (
                dt.format("%d.%m.%y").to_string(),
                dt.format("%H:%M").to_string(),
            )
        }
        None => ("?".into(), "?".into()),
    }
}

fn fmt_mode(mode: u32, is_dir: bool, is_link: bool) -> String {
    let mut s = String::with_capacity(10);
    s.push(if is_link {
        'l'
    } else if is_dir {
        'd'
    } else {
        '-'
    });
    for shift in [6, 3, 0] {
        let bits = (mode >> shift) & 7;
        s.push(if bits & 4 != 0 { 'r' } else { '-' });
        s.push(if bits & 2 != 0 { 'w' } else { '-' });
        s.push(if bits & 1 != 0 { 'x' } else { '-' });
    }
    s
}

/// Bytes a copy will move: regular files only, symlinks are not followed.
pub(crate) fn measure(path: &Path, ctx: &JobCtx) -> Result<u64> {
    ctx.check()?;
    let meta = fs::symlink_metadata(path)?;
    if meta.is_dir() {
        let mut total = 0;
        for child in fs::read_dir(path)? {
            total += measure(&child?.path(), ctx)?;
        }
        Ok(total)
    } else if meta.file_type().is_symlink() {
        Ok(0)
    } else {
        Ok(meta.len())
    }
}

/// Copy with progress, checking for cancel between 1 MB chunks.
struct Copier<'a> {
    ctx: &'a JobCtx,
    done: u64,
    total: u64,
}

impl Copier<'_> {
    fn copy(&mut self, src: &Path, dst: &Path) -> Result<()> {
        self.ctx.check()?;
        let meta = fs::symlink_metadata(src)?;
        if meta.file_type().is_symlink() {
            // Copy the link, not what it points at.
            std::os::unix::fs::symlink(fs::read_link(src)?, dst)?;
        } else if meta.is_dir() {
            fs::create_dir(dst).with_context(|| format!("create {}", dst.display()))?;
            fs::set_permissions(dst, meta.permissions()).ok();
            for child in fs::read_dir(src)? {
                let child = child?;
                self.copy(&child.path(), &dst.join(child.file_name()))?;
            }
        } else {
            self.copy_file(src, dst, &meta)?;
        }
        Ok(())
    }

    fn copy_file(&mut self, src: &Path, dst: &Path, meta: &fs::Metadata) -> Result<()> {
        use std::io::{Read, Write};
        let mut from = fs::File::open(src).with_context(|| format!("open {}", src.display()))?;
        let mut to = fs::File::create(dst).with_context(|| format!("create {}", dst.display()))?;
        let mut buf = vec![0u8; 1 << 20];
        loop {
            self.ctx.check()?;
            let n = from.read(&mut buf)?;
            if n == 0 {
                break;
            }
            to.write_all(&buf[..n])?;
            self.done += n as u64;
            self.ctx.progress(self.done, Some(self.total));
        }
        to.set_permissions(meta.permissions()).ok();
        Ok(())
    }
}

/// Copy `src` to `dst` as a job body. On any failure, including cancel, remove the partial
/// target: `target_for` guaranteed it did not exist, so everything there is ours.
#[cfg(test)]
fn copy_job(src: &Path, dst: &Path, ctx: &JobCtx) -> Result<u64> {
    copy_part(src, dst, ctx, 0, None)
}

/// `copy_job` as one part of a bigger job: progress counts from `base` toward `grand` (the
/// whole job's bytes), so several items share one progress bar.
fn copy_part(src: &Path, dst: &Path, ctx: &JobCtx, base: u64, grand: Option<u64>) -> Result<u64> {
    let total = measure(src, ctx)?;
    ctx.progress(base, Some(grand.unwrap_or(total)));
    let mut c = Copier {
        ctx,
        done: base,
        total: grand.unwrap_or(total),
    };
    if let Err(e) = c.copy(src, dst) {
        let cleanup = match fs::symlink_metadata(dst) {
            Ok(m) if m.is_dir() => fs::remove_dir_all(dst),
            Ok(_) => fs::remove_file(dst),
            Err(_) => Ok(()),
        };
        return Err(match cleanup {
            Ok(()) => e.context("partial copy removed"),
            Err(ce) => e.context(format!("partial copy left at {}: {ce}", dst.display())),
        });
    }
    // Proof of a copy: the target is there and every byte arrived.
    let landed = measure(dst, ctx)?;
    if landed != total {
        bail!("copied {landed} of {total} bytes");
    }
    Ok(total)
}

/// The folder a target lands in, by name only: labels are for the news bar, not for paths.
pub(crate) fn short_dir(dst: &Path) -> String {
    dst.parent()
        .and_then(|p| p.file_name())
        .map_or_else(|| "/".into(), |n| sanitize(&n.to_string_lossy()))
}

/// Shared checks for copy and move. The destination is the dialog's choice, or the item's
/// name in the other panel. Something already there is replaced only when the person said so,
/// and only file over file: folders are never merged.
fn target_for(e: &Entry, ctx: &ActionCtx) -> Result<PathBuf> {
    let dst = match (ctx.dest, ctx.target_dir) {
        (Some(d), _) => d.to_path_buf(),
        (None, Some(dir)) => dir.join(&e.name),
        (None, None) => bail!("the other panel is not a folder"),
    };
    if dst == e.path {
        bail!("{} is already there", sanitize(&e.name));
    }
    if let Ok(there) = fs::symlink_metadata(&dst) {
        if !ctx.overwrite {
            bail!("{} already exists", sanitize(&dst.display().to_string()));
        }
        if there.is_dir() || (e.is_dir && !e.is_link) {
            bail!("folders are not merged; rename instead");
        }
    }
    let parent = dst.parent().unwrap_or(Path::new("/"));
    if e.is_dir && !e.is_link && parent.starts_with(&e.path) {
        bail!("cannot put a folder inside itself");
    }
    Ok(dst)
}

/// "notes.txt", or "notes.txt as notes (1).txt" when the dialog gave it a new name.
fn shown_as(e: &Entry, dst: &Path) -> String {
    match dst.file_name().map(|n| n.to_string_lossy()) {
        Some(n) if n != e.name => format!("{} as {}", sanitize(&e.name), sanitize(&n)),
        _ => sanitize(&e.name),
    }
}

/// Delete one entry: a file, a link (never what it points at), or an *empty* folder. A
/// recursive delete is a bulk action and needs the measured-cost dialog, not a re-press.
fn delete_entry(e: &Entry) -> Result<()> {
    if e.is_dir && !e.is_link {
        fs::remove_dir(&e.path).map_err(|err| {
            if err.raw_os_error() == Some(39) {
                anyhow::anyhow!(
                    "{} is not empty; recursive delete needs the cost dialog (not built yet)",
                    sanitize(&e.name)
                )
            } else {
                anyhow::Error::new(err).context("delete")
            }
        })?;
    } else {
        fs::remove_file(&e.path).context("delete")?;
    }
    // Proof of a delete is absence, not the return code.
    if fs::symlink_metadata(&e.path).is_ok() {
        bail!("{} is still there after delete", sanitize(&e.name));
    }
    Ok(())
}

/// Where a copy is written before it is renamed into place: next to the target, hidden.
/// A failed or cancelled copy then removes only this, never a file it was replacing.
fn partial_path(dst: &Path) -> PathBuf {
    let name = dst
        .file_name()
        .map_or_else(|| "copy".into(), |n| n.to_string_lossy().into_owned());
    dst.with_file_name(format!(".{name}.drax-partial"))
}

/// Copy to the side, prove it, then rename over the target in one step.
fn copy_into_place(src: &Path, dst: &Path, ctx: &JobCtx) -> Result<u64> {
    copy_into_place_part(src, dst, ctx, 0, None)
}

pub(crate) fn copy_into_place_part(
    src: &Path,
    dst: &Path,
    ctx: &JobCtx,
    base: u64,
    grand: Option<u64>,
) -> Result<u64> {
    let tmp = partial_path(dst);
    let bytes = copy_part(src, &tmp, ctx, base, grand)?;
    fs::rename(&tmp, dst).with_context(|| format!("put {} in place", dst.display()))?;
    Ok(bytes)
}

impl Provider for FilesProvider {
    fn source(&self) -> Source {
        Source::Files
    }

    fn title(&self) -> String {
        let here = sanitize(&self.cwd.display().to_string());
        let sort_tag = if self.sort == crate::config::FileSort::Name {
            String::new()
        } else {
            format!("  [sort: {}]", self.sort.short())
        };
        match (&self.loader, self.slow) {
            (Some(l), _) => format!("{here}{sort_tag}  [reading details {}/{}]", l.done, l.total),
            (None, true) => format!("{here}{sort_tag}  [slow mount: Ctrl+R refreshes]"),
            (None, false) => format!("{here}{sort_tag}"),
        }
    }

    fn columns(&self) -> Vec<Column> {
        vec![
            Column::new("Name", Constraint::Fill(1)),
            Column::new("Size", Constraint::Length(9)).right(),
            Column::new("Date", Constraint::Length(8)),
            Column::new("Time", Constraint::Length(5)).right(),
        ]
    }

    fn items(&self) -> &[Item] {
        &self.items
    }

    fn refresh(&mut self) -> Result<()> {
        // A new read: any background reader of the old listing stops.
        self.loader = None;
        self.slow = self.slow_override.unwrap_or_else(|| is_slow_fs(&self.cwd));
        let rd = fs::read_dir(&self.cwd).with_context(|| format!("open {}", self.cwd.display()))?;
        let mut entries: Vec<Entry> = Vec::new();
        self.truncated = false;
        for de in rd.flatten() {
            if entries.len() >= LISTING_CAP {
                self.truncated = true;
                break;
            }
            let name = de.file_name().to_string_lossy().into_owned();
            if !self.show_hidden && name.starts_with('.') {
                continue;
            }
            entries.push(if self.slow {
                quick_entry(&de, name)
            } else {
                read_entry(de.path(), name)
            });
        }
        // Folders always first, then apply the configured sort order.
        let sort = self.sort;
        entries.sort_by(|a, b| {
            b.is_dir.cmp(&a.is_dir).then_with(|| {
                let name_cmp = || a.name.to_lowercase().cmp(&b.name.to_lowercase());
                match sort {
                    crate::config::FileSort::Name => name_cmp(),
                    crate::config::FileSort::NameDesc => name_cmp().reverse(),
                    crate::config::FileSort::Size => b.size.cmp(&a.size).then_with(name_cmp),
                    crate::config::FileSort::Modified => b.mtime.cmp(&a.mtime).then_with(name_cmp),
                    crate::config::FileSort::Extension => {
                        let ext = |n: &str| {
                            Path::new(n)
                                .extension()
                                .and_then(|e| e.to_str())
                                .unwrap_or("")
                                .to_ascii_lowercase()
                        };
                        ext(&a.name).cmp(&ext(&b.name)).then_with(name_cmp)
                    }
                }
            })
        });
        if let Some(parent) = self.cwd.parent() {
            let mut up = read_entry(parent.to_path_buf(), "..".into());
            up.is_up = true;
            entries.insert(0, up);
        }
        self.entries = entries;
        self.rebuild_items();
        if self.slow {
            self.start_loader();
        }
        Ok(())
    }

    fn poll(&mut self) -> bool {
        let Some(l) = &mut self.loader else {
            return false;
        };
        let got: Vec<Details> = l.rx.try_iter().collect();
        l.done += got.len();
        if l.done >= l.total {
            self.loader = None;
        }
        if got.is_empty() {
            return false;
        }
        for d in got {
            if let Some(e) = self
                .entries
                .iter_mut()
                .find(|e| e.name == d.name && !e.is_up)
            {
                e.is_dir = e.is_dir || d.is_dir;
                e.size = d.size;
                e.mode = d.mode;
                e.mtime = d.mtime;
                e.known = true;
            }
        }
        self.rebuild_items();
        true
    }

    fn status(&self, idx: usize) -> String {
        let Some(e) = self.entries.get(idx) else {
            return String::new();
        };
        let mut s = format!(
            "{}  {}",
            sanitize(&e.name),
            if e.is_dir {
                "folder".to_string()
            } else {
                format!("{} bytes", e.size)
            }
        );
        if self.truncated {
            s.push_str(&format!("  [listing cut at {LISTING_CAP}]"));
        }
        s
    }

    fn activate(&mut self, idx: usize) -> Result<Nav> {
        let Some(e) = self.entries.get(idx) else {
            return Ok(Nav::Stay);
        };
        if e.is_up {
            return self.back();
        }
        if e.is_dir {
            return self.enter_dir(e.path.clone(), None);
        }
        Ok(Nav::Stay)
    }

    fn back(&mut self) -> Result<Nav> {
        let Some(parent) = self.cwd.parent().map(Path::to_path_buf) else {
            return Ok(Nav::Stay);
        };
        let came_from = self
            .cwd
            .file_name()
            .map(|n| n.to_string_lossy().into_owned());
        self.enter_dir(parent, came_from)
    }

    fn goto(&mut self, path: &Path) -> Result<Nav> {
        let target = if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.cwd.join(path)
        };
        let target = target
            .canonicalize()
            .with_context(|| format!("cd {}", path.display()))?;
        if !target.is_dir() {
            bail!("{} is not a folder", target.display());
        }
        self.enter_dir(target, None)
    }

    fn action(&self, key: u8, idx: usize) -> Option<ActionDef> {
        let on_up = self.entries.get(idx).is_none_or(|e| e.is_up);
        const NOTHING: &str = "nothing selected";
        let is_dir = self.entries.get(idx).is_some_and(|e| e.is_dir);
        Some(match key {
            4 => ActionDef::new("Edit")
                .withheld_if(on_up, NOTHING)
                .withheld_if(is_dir, "a folder; Enter opens it"),
            5 => ActionDef::new("Copy")
                .into_other_panel()
                .withheld_if(on_up, NOTHING),
            6 => ActionDef::new("Move")
                .into_other_panel()
                .withheld_if(on_up, NOTHING),
            7 => ActionDef::new("Mkdir").prompt("New folder: "),
            // A folder is measured and its cost shown before it is deleted (the dialog is the
            // confirmation); a file or link arms and goes on the second press.
            8 if is_dir && !self.entries.get(idx).is_some_and(|e| e.is_link) => {
                ActionDef::new("Delete…").withheld_if(on_up, NOTHING)
            }
            8 => ActionDef::new("Delete")
                .destructive()
                .withheld_if(on_up, NOTHING),
            _ => return None,
        })
    }

    fn details(&self, idx: usize) -> Vec<(String, String)> {
        let Some(e) = self.entries.get(idx) else {
            return vec![];
        };
        let (date, time) = fmt_time(e.mtime);
        let mut rows = vec![
            ("Name".into(), sanitize(&e.name)),
            ("Path".into(), sanitize(&e.path.display().to_string())),
            ("Mode".into(), fmt_mode(e.mode, e.is_dir, e.is_link)),
            (
                "Size".into(),
                if e.is_dir {
                    "folder".into()
                } else {
                    format!("{} bytes", e.size)
                },
            ),
            ("Modified".into(), format!("{date} {time}")),
        ];
        if e.is_link {
            let t = fs::read_link(&e.path).map(|t| t.display().to_string());
            rows.push((
                "Link to".into(),
                sanitize(&t.unwrap_or_else(|e| e.to_string())),
            ));
        }
        rows
    }

    fn perform(&mut self, key: u8, idx: usize, ctx: &ActionCtx) -> Result<Outcome> {
        match key {
            4 => {
                let e = self.selected(idx)?;
                if e.is_dir {
                    bail!("{} is a folder", sanitize(&e.name));
                }
                Ok(Outcome::RunInTerminal(super::edit_in_terminal(
                    &self.editor,
                    &e.path,
                )))
            }
            5 => {
                let e = self.selected(idx)?;
                let dst = target_for(e, ctx)?;
                let (src, name) = (e.path.clone(), shown_as(e, &dst));
                let label = format!("Copy {name} → {}/", short_dir(&dst));
                if !cfg!(test) {
                    return Ok(Outcome::DurableJob {
                        label,
                        spec: crate::durable_jobs::DurableSpec::Copy {
                            pairs: vec![(src, dst)],
                        },
                    });
                }
                Ok(Outcome::Job(JobSpec::new(
                    label,
                    Some(e.name.clone()),
                    move |ctx| {
                        let started = std::time::Instant::now();
                        let bytes = copy_into_place(&src, &dst, ctx)?;
                        Ok(JobEnd::Done(format!(
                            "Copied {name} ({}) in {}",
                            human_bytes(bytes),
                            human_duration(started.elapsed())
                        )))
                    },
                )))
            }
            6 => {
                let e = self.selected(idx)?;
                let dst = target_for(e, ctx)?;
                let name = shown_as(e, &dst);
                match fs::rename(&e.path, &dst) {
                    Ok(()) => Ok(Outcome::Done(format!("Moved {name} → {}", dst.display()))),
                    // EXDEV: a different filesystem, so rename cannot work. Copy, then remove
                    // the source only once the copy is proven complete.
                    Err(err) if err.raw_os_error() == Some(18) => {
                        let (src, is_dir) = (e.path.clone(), e.is_dir && !e.is_link);
                        let label = format!("Move {name} → {}/", short_dir(&dst));
                        if !cfg!(test) {
                            return Ok(Outcome::DurableJob {
                                label,
                                spec: crate::durable_jobs::DurableSpec::Move {
                                    pairs: vec![(src, dst)],
                                },
                            });
                        }
                        Ok(Outcome::Job(JobSpec::new(
                            label,
                            Some(e.name.clone()),
                            move |ctx| {
                                let bytes = copy_into_place(&src, &dst, ctx)?;
                                if is_dir {
                                    fs::remove_dir_all(&src)?;
                                } else {
                                    fs::remove_file(&src)?;
                                }
                                Ok(JobEnd::Done(format!(
                                    "Moved {name} ({}) across filesystems",
                                    human_bytes(bytes)
                                )))
                            },
                        )))
                    }
                    Err(err) => Err(err).context("move"),
                }
            }
            7 => {
                let name = ctx.input.map(str::trim).unwrap_or_default();
                if name.is_empty() || name.contains('/') {
                    bail!("folder name must be non-empty and contain no '/'");
                }
                let path = self.cwd.join(name);
                fs::create_dir(&path).with_context(|| format!("mkdir {}", path.display()))?;
                Ok(Outcome::Done(format!("Created {}", sanitize(name))))
            }
            8 => {
                let e = self.selected(idx)?;
                if e.is_dir && !e.is_link {
                    return Ok(Outcome::Job(crate::rmtree::measure_spec(
                        vec![e.path.clone()],
                        vec![e.name.clone()],
                    )));
                }
                delete_entry(e)?;
                Ok(Outcome::Done(format!("Deleted {}", sanitize(&e.name))))
            }
            _ => bail!("F{key} does nothing here"),
        }
    }

    fn current_dir(&self) -> Option<&Path> {
        Some(&self.cwd)
    }

    /// Copy, move and delete take marked items.
    fn multi(&self, key: u8) -> bool {
        matches!(key, 5 | 6 | 8)
    }

    fn perform_many(&mut self, key: u8, idxs: &[usize], ctx: &ActionCtx) -> Result<Outcome> {
        let entries: Vec<&Entry> = idxs
            .iter()
            .map(|&i| self.selected(i))
            .collect::<Result<_>>()?;
        if entries.iter().any(|e| e.is_up) {
            bail!(".. cannot be marked");
        }
        let n = entries.len();
        if key == 8 && entries.iter().any(|e| e.is_dir && !e.is_link) {
            // Folders among them: measure the lot and show the cost first.
            return Ok(Outcome::Job(crate::rmtree::measure_spec(
                entries.iter().map(|e| e.path.clone()).collect(),
                entries.iter().map(|e| e.name.clone()).collect(),
            )));
        }
        if key == 8 {
            // Each one on its own: one that cannot go (a full folder) does not stop the rest,
            // and the verdict names what is left.
            let failed: Vec<String> = entries
                .iter()
                .filter_map(|e| delete_entry(e).err().map(|err| format!("{err:#}")))
                .collect();
            if failed.is_empty() {
                return Ok(Outcome::Done(format!("Deleted {n} items")));
            }
            bail!(
                "deleted {} of {n}; left: {}",
                n - failed.len(),
                failed.join("; ")
            );
        }
        if !matches!(key, 5 | 6) {
            bail!("F{key} works on one item at a time");
        }
        // Check every target before touching anything: one refusal stops the whole plan.
        let plan: Vec<(PathBuf, PathBuf, bool)> = entries
            .iter()
            .map(|e| Ok((e.path.clone(), target_for(e, ctx)?, e.is_dir && !e.is_link)))
            .collect::<Result<_>>()?;
        let keys: Vec<String> = entries.iter().map(|e| e.name.clone()).collect();
        let into = short_dir(&plan[0].1);
        let moving = key == 6;
        let (verb, done_verb) = if moving {
            ("Move", "Moved")
        } else {
            ("Copy", "Copied")
        };
        let label = format!("{verb} {n} items → {into}/");
        if !cfg!(test) {
            let pairs: Vec<(PathBuf, PathBuf)> = plan.into_iter().map(|(s, d, _)| (s, d)).collect();
            let spec = if moving {
                crate::durable_jobs::DurableSpec::Move { pairs }
            } else {
                crate::durable_jobs::DurableSpec::Copy { pairs }
            };
            return Ok(Outcome::DurableJob { label, spec });
        }
        Ok(Outcome::Job(
            JobSpec::new(label, None, move |ctx| {
                let started = std::time::Instant::now();
                // One progress bar for the lot (a move only copies across filesystems).
                let grand = if moving {
                    None
                } else {
                    Some(
                        plan.iter()
                            .map(|(s, _, _)| measure(s, ctx))
                            .sum::<Result<u64>>()?,
                    )
                };
                let (mut bytes, mut finished) = (0u64, 0usize);
                for (src, dst, is_dir) in &plan {
                    let step = if moving {
                        match fs::rename(src, dst) {
                            Ok(()) => Ok(0),
                            // EXDEV: copy, prove it, then remove the source.
                            Err(err) if err.raw_os_error() == Some(18) => {
                                copy_into_place_part(src, dst, ctx, bytes, None).and_then(|b| {
                                    if *is_dir {
                                        fs::remove_dir_all(src)?;
                                    } else {
                                        fs::remove_file(src)?;
                                    }
                                    Ok(b)
                                })
                            }
                            Err(err) => Err(anyhow::Error::new(err).context("move")),
                        }
                    } else {
                        copy_into_place_part(src, dst, ctx, bytes, grand)
                    };
                    match step {
                        Ok(b) => {
                            bytes += b;
                            finished += 1;
                        }
                        Err(e) => return Err(e.context(format!("{finished} of {n} done"))),
                    }
                }
                Ok(JobEnd::Done(format!(
                    "{done_verb} {n} items ({}) in {}",
                    human_bytes(bytes),
                    human_duration(started.elapsed())
                )))
            })
            .busy_all(keys),
        ))
    }

    fn configure(&mut self, config: &crate::config::Config) -> bool {
        let changed = self.show_hidden != config.show_hidden || self.sort != config.file_sort;
        self.show_hidden = config.show_hidden;
        self.sort = config.file_sort;
        self.editor = config.resolved_editor().0;
        changed
    }

    /// Pick up changes made elsewhere (another shell, a finished job). Not on a slow mount:
    /// re-reading a network folder every 2 s would keep the link busy for nothing.
    fn refresh_every(&self) -> Option<std::time::Duration> {
        (!self.slow).then(|| std::time::Duration::from_secs(2))
    }

    fn loading(&self) -> bool {
        self.loader.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// On a slow mount the listing shows at once with names and types; sizes and dates
    /// arrive from the background reader, and there is no timed refresh.
    #[test]
    fn a_slow_folder_lists_first_and_fills_in_after() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        fs::write(dir.path().join("big.bin"), vec![0u8; 4096]).unwrap();
        let mut p = FilesProvider::new(dir.path()).unwrap();
        p.force_slow(true);
        p.refresh().unwrap();
        let row =
            |p: &FilesProvider, n: &str| p.items.iter().find(|i| i.name == n).cloned().unwrap();
        assert_eq!(
            row(&p, "sub").kind,
            ItemKind::Dir,
            "type comes with the listing"
        );
        assert_eq!(
            row(&p, "big.bin").cols[0],
            "…",
            "size not read yet: listed first"
        );
        assert_eq!(
            p.refresh_every(),
            None,
            "no timed re-read of a network folder"
        );
        let start = std::time::Instant::now();
        while p.loader.is_some() && start.elapsed().as_secs() < 5 {
            p.poll();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(row(&p, "big.bin").cols[0], "4096", "size filled in");
        assert!(!p.title().contains("reading"), "{}", p.title());
    }

    #[test]
    fn reading_again_stops_the_old_reader() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..50 {
            fs::write(dir.path().join(format!("f{i}")), "x").unwrap();
        }
        let mut p = FilesProvider::new(dir.path()).unwrap();
        p.force_slow(true);
        p.refresh().unwrap();
        let old_stop = p.loader.as_ref().map(|l| l.stop.clone()).unwrap();
        p.refresh().unwrap();
        assert!(
            old_stop.load(Ordering::Relaxed),
            "the old reader was told to stop"
        );
    }

    /// Overwriting with a copy that is cancelled halfway must leave the old file as it was.
    #[test]
    fn a_cancelled_overwrite_keeps_the_original() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("big");
        fs::write(&src, vec![1u8; 4 << 20]).unwrap();
        let dst = dir.path().join("there");
        fs::write(&dst, "precious").unwrap();
        let ctx = JobCtx::detached(Some(1 << 20));
        assert!(copy_into_place(&src, &dst, &ctx).is_err());
        assert_eq!(fs::read_to_string(&dst).unwrap(), "precious");
        assert!(
            !partial_path(&dst).exists(),
            "the partial copy is cleaned up"
        );
    }

    #[test]
    fn a_copy_cancelled_midway_removes_its_partial_target() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("tree");
        fs::create_dir_all(src.join("deep")).unwrap();
        for i in 0..5 {
            fs::write(src.join(format!("deep/f{i}")), vec![1u8; 1 << 20]).unwrap();
        }
        let dst = dir.path().join("copy");
        // Cancel once 2 of the 5 MB have arrived: files and folders already exist at dst.
        let ctx = JobCtx::detached(Some(2 << 20));
        let err = copy_job(&src, &dst, &ctx).unwrap_err();
        assert!(format!("{err:#}").contains("cancelled"), "{err:#}");
        assert!(!dst.exists(), "partial copy left behind");
        assert!(src.join("deep/f4").exists(), "source untouched");
    }

    #[test]
    fn a_complete_copy_is_proven_byte_for_byte() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("f");
        fs::write(&src, vec![9u8; 3 << 20]).unwrap();
        let dst = dir.path().join("g");
        let bytes = copy_job(&src, &dst, &JobCtx::detached(None)).unwrap();
        assert_eq!(bytes, 3 << 20);
        assert_eq!(fs::read(&dst).unwrap(), fs::read(&src).unwrap());
    }
}
