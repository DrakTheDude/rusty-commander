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

struct ArchiveState {
    archive_path: PathBuf,
    kind: crate::archive::ArchiveKind,
    /// Virtual subfolder inside the archive (`""` = archive root).
    inner_dir: String,
    /// Full member list cached when the archive was opened.
    all: Vec<crate::archive::ArchiveEntry>,
    /// Current visible virtual children in `inner_dir` (index aligned with `entries` after `..`).
    children: Vec<crate::archive::VirtualChild>,
}

pub struct FilesProvider {
    cwd: PathBuf,
    entries: Vec<Entry>,
    items: Vec<Item>,
    truncated: bool,
    show_hidden: bool,
    sort: crate::config::FileSort,
    use_trash: bool,
    editor: String,
    /// Active read-only virtual archive view (entered via `Enter` on `.tar*`/`.zip`/`.deb`).
    archive: Option<ArchiveState>,
    /// The folder is on a network or WSL drive mount: every stat is a round trip, so details
    /// load in the background and there is no timed auto-refresh.
    slow: bool,
    /// Tests only: pretend the folder is (or is not) slow.
    slow_override: Option<bool>,
    loader: Option<Loader>,
}

/// Filesystems where a stat is a network round trip: 9p (WSL drives and shares),
/// CIFS/SMB, NFS, AFP, WebDAV, FUSE (GVfs, sshfs, macFUSE).
fn is_slow_fs(dir: &Path) -> bool {
    let Ok(c) = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes()) else {
        return false;
    };
    let mut s: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c` is a valid C string and `s` a writable statfs for the call's duration.
    if unsafe { libc::statfs(c.as_ptr(), &mut s) } != 0 {
        return false;
    }
    #[cfg(target_os = "macos")]
    {
        // SAFETY: `f_fstypename` is a NUL-terminated fixed-size char array on Darwin.
        let fs_type = unsafe { std::ffi::CStr::from_ptr(s.f_fstypename.as_ptr()) }
            .to_string_lossy()
            .to_ascii_lowercase();
        matches!(
            fs_type.as_str(),
            "smbfs" | "nfs" | "afpfs" | "webdav" | "macfuse" | "osxfuse" | "fuse-t"
        )
    }
    #[cfg(not(target_os = "macos"))]
    {
        const SLOW: [i64; 6] = [
            0x0102_1997,
            0xFF53_4D42,
            0xFE53_4D42,
            0x517B,
            0x6969,
            0x6573_5546,
        ];
        SLOW.contains(&(s.f_type as i64))
    }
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
            use_trash: false,
            editor: super::default_editor(),
            archive: None,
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

    fn build_archive_view(&mut self) {
        let Some(arch) = &mut self.archive else {
            return;
        };
        let children = crate::archive::children_of(&arch.all, &arch.inner_dir);
        let mut items = Vec::with_capacity(children.len() + 1);
        items.push(Item {
            key: "..".into(),
            name: "..".into(),
            cols: vec!["►UP--DIR◄".into(), String::new(), String::new()],
            kind: ItemKind::Up,
        });
        for ch in &children {
            let (size, kind) = if ch.is_dir {
                ("►SUB-DIR◄".into(), ItemKind::Dir)
            } else {
                (human_size(ch.size), ItemKind::File)
            };
            items.push(Item {
                key: format!("arch:{}", ch.full_path),
                name: sanitize(&ch.name),
                cols: vec![size, ch.date.clone(), ch.time.clone()],
                kind,
            });
        }
        arch.children = children;
        self.entries.clear();
        self.items = items;
        self.truncated = false;
    }

    fn enter_archive(&mut self, archive_path: PathBuf, kind: crate::archive::ArchiveKind) -> Result<Nav> {
        let all = crate::archive::list_entries(&archive_path, kind)?;
        self.loader = None;
        self.archive = Some(ArchiveState {
            archive_path,
            kind,
            inner_dir: String::new(),
            all,
            children: Vec::new(),
        });
        self.build_archive_view();
        Ok(Nav::Moved(0))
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
        use std::os::unix::fs::PermissionsExt;
        self.ctx.check()?;
        let meta = fs::symlink_metadata(src)?;
        if meta.file_type().is_symlink() {
            // Copy the link, not what it points at.
            std::os::unix::fs::symlink(fs::read_link(src)?, dst)?;
        } else if meta.is_dir() {
            fs::create_dir(dst).with_context(|| format!("create {}", dst.display()))?;
            let safe_mode = meta.permissions().mode() & !0o6000;
            fs::set_permissions(dst, fs::Permissions::from_mode(safe_mode)).ok();
            for child in fs::read_dir(src)? {
                let child = child?;
                self.copy(&child.path(), &dst.join(child.file_name()))?;
            }
        } else if meta.file_type().is_file() {
            self.copy_file(src, dst, &meta)?;
        } else {
            bail!("refusing to copy special file {}", src.display());
        }
        Ok(())
    }

    fn copy_file(&mut self, src: &Path, dst: &Path, _meta: &fs::Metadata) -> Result<()> {
        use std::io::{Read, Write};
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        // Open source without following symlinks and without blocking on FIFOs/devices.
        let mut from = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(src)
            .with_context(|| format!("open {}", src.display()))?;
        let fd_meta = from
            .metadata()
            .with_context(|| format!("stat {}", src.display()))?;
        if !fd_meta.file_type().is_file() {
            bail!("{} is not a regular file", src.display());
        }
        // Strip setuid/setgid bits so a privileged copy can never mint a setuid-root binary.
        let safe_mode = fd_meta.permissions().mode() & !0o6000;
        let mut to = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(safe_mode & 0o777)
            .custom_flags(libc::O_NOFOLLOW)
            .open(dst)
            .with_context(|| format!("create {}", dst.display()))?;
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
        #[cfg(target_os = "macos")]
        {
            use std::os::fd::AsRawFd;
            const COPYFILE_XATTR: u32 = 1 << 2;
            unsafe extern "C" {
                fn fcopyfile(
                    from: libc::c_int,
                    to: libc::c_int,
                    state: *mut libc::c_void,
                    flags: u32,
                ) -> libc::c_int;
            }
            // Preserve com.apple.quarantine and Finder xattrs across volumes without copying mode bits.
            // SAFETY: both descriptors are open regular files; NULL state is allowed by copyfile(3).
            let _ = unsafe {
                fcopyfile(
                    from.as_raw_fd(),
                    to.as_raw_fd(),
                    std::ptr::null_mut(),
                    COPYFILE_XATTR,
                )
            };
        }
        to.set_permissions(fs::Permissions::from_mode(safe_mode)).ok();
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
            if err.raw_os_error() == Some(libc::ENOTEMPTY) {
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

/// Where a copy is written before it is renamed into place: next to the target, hidden,
/// with an unpredictable suffix so pre-planted symlinks in shared directories cannot be hit.
fn partial_path(dst: &Path) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let name = dst
        .file_name()
        .map_or_else(|| "copy".into(), |n| n.to_string_lossy().into_owned());
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    dst.with_file_name(format!(
        ".{name}.rusty-{}-{nanos:x}-{seq:x}.partial",
        std::process::id()
    ))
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
    copy_into_place_part_checked(src, dst, ctx, base, grand, true)
}

pub(crate) fn copy_into_place_part_checked(
    src: &Path,
    dst: &Path,
    ctx: &JobCtx,
    base: u64,
    grand: Option<u64>,
    overwrite: bool,
) -> Result<u64> {
    if !overwrite && fs::symlink_metadata(dst).is_ok() {
        bail!("{} already exists (overwrite=false)", dst.display());
    }
    let tmp = partial_path(dst);
    let bytes = copy_part(src, &tmp, ctx, base, grand)?;
    let fin = if overwrite {
        fs::rename(&tmp, dst)
    } else {
        let is_dir = fs::symlink_metadata(&tmp)
            .map(|m| m.is_dir() && !m.file_type().is_symlink())
            .unwrap_or(false);
        if is_dir {
            if fs::symlink_metadata(dst).is_ok() {
                Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    "destination appeared concurrently",
                ))
            } else {
                fs::rename(&tmp, dst)
            }
        } else {
            // Atomic no-overwrite finalize for regular files/symlinks: fails with EEXIST if `dst` appeared.
            fs::hard_link(&tmp, dst).and_then(|()| fs::remove_file(&tmp))
        }
    };
    if let Err(err) = fin {
        let _ = fs::remove_dir_all(&tmp).or_else(|_| fs::remove_file(&tmp));
        return Err(err).with_context(|| format!("put {} in place", dst.display()));
    }
    Ok(bytes)
}

impl Provider for FilesProvider {
    fn source(&self) -> Source {
        Source::Files
    }

    fn title(&self) -> String {
        if let Some(arch) = &self.archive {
            let file = sanitize(&arch.archive_path.display().to_string());
            let sub = if arch.inner_dir.is_empty() {
                String::new()
            } else {
                sanitize(&arch.inner_dir)
            };
            return format!("{file}#/{sub}  [{}]", arch.kind.label());
        }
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
        if self.archive.is_some() {
            self.build_archive_view();
            return Ok(());
        }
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
        if let Some(arch) = &self.archive {
            if idx == 0 {
                return format!(
                    "archive {} · Enter/Backspace leaves folder · F5 extracts · F3 views",
                    sanitize(&arch.archive_path.display().to_string())
                );
            }
            if let Some(ch) = arch.children.get(idx - 1) {
                return format!(
                    "{}  {}  {}  (read-only archive · F3 view · F5 extract)",
                    sanitize(&ch.full_path),
                    ch.mode_str,
                    if ch.is_dir {
                        "folder".to_string()
                    } else {
                        format!("{} bytes", ch.size)
                    }
                );
            }
            return "Read-only archive".into();
        }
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
        if let Some(arch) = &mut self.archive {
            if idx == 0 {
                return self.back();
            }
            if let Some(ch) = arch.children.get(idx - 1).cloned()
                && ch.is_dir
            {
                arch.inner_dir = ch.full_path;
                self.build_archive_view();
                return Ok(Nav::Moved(0));
            }
            return Ok(Nav::Stay);
        }
        let Some(e) = self.entries.get(idx) else {
            return Ok(Nav::Stay);
        };
        if e.is_up {
            return self.back();
        }
        if e.is_dir {
            return self.enter_dir(e.path.clone(), None);
        }
        if let Some(kind) = crate::archive::detect_archive(&e.path) {
            return self.enter_archive(e.path.clone(), kind);
        }
        Ok(Nav::Stay)
    }

    fn back(&mut self) -> Result<Nav> {
        if let Some(mut arch) = self.archive.take() {
            if arch.inner_dir.is_empty() {
                let arch_name = arch
                    .archive_path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned());
                self.refresh()?;
                let pos = arch_name
                    .and_then(|n| self.entries.iter().position(|e| e.name == n))
                    .unwrap_or(0);
                return Ok(Nav::Moved(pos));
            }
            let came_from = arch
                .inner_dir
                .rsplit('/')
                .next()
                .map(str::to_string);
            arch.inner_dir = match arch.inner_dir.rsplit_once('/') {
                Some((parent, _)) => parent.to_string(),
                None => String::new(),
            };
            self.archive = Some(arch);
            self.build_archive_view();
            let pos = came_from
                .and_then(|n| {
                    self.archive
                        .as_ref()?
                        .children
                        .iter()
                        .position(|c| c.name == n)
                        .map(|i| i + 1)
                })
                .unwrap_or(0);
            return Ok(Nav::Moved(pos));
        }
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
        self.archive = None;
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
        if let Some(arch) = &self.archive {
            let on_up = idx == 0 || arch.children.get(idx - 1).is_none();
            const RO: &str = "read-only archive; F5 extracts to other panel";
            return Some(match key {
                4 => ActionDef::new("Edit").withheld_if(true, RO),
                5 => ActionDef::new("Extract")
                    .into_other_panel()
                    .withheld_if(on_up, "nothing selected"),
                6 => ActionDef::new("Move").withheld_if(true, RO),
                7 => ActionDef::new("Mkdir").withheld_if(true, RO),
                8 => ActionDef::new("Delete").withheld_if(true, RO),
                _ => return None,
            });
        }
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
            8 if self.use_trash => ActionDef::new("Trash")
                .destructive()
                .withheld_if(on_up, NOTHING),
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
        if let Some(arch) = &self.archive {
            if idx == 0 {
                return vec![
                    ("Archive".into(), sanitize(&arch.archive_path.display().to_string())),
                    ("Format".into(), arch.kind.label().into()),
                    ("Members".into(), arch.all.len().to_string()),
                ];
            }
            let Some(ch) = arch.children.get(idx - 1) else {
                return vec![];
            };
            return vec![
                ("Archive".into(), sanitize(&arch.archive_path.display().to_string())),
                ("Member".into(), sanitize(&ch.full_path)),
                ("Mode".into(), ch.mode_str.clone()),
                (
                    "Size".into(),
                    if ch.is_dir {
                        "folder".into()
                    } else {
                        format!("{} bytes", ch.size)
                    },
                ),
                ("Modified".into(), format!("{} {}", ch.date, ch.time)),
            ];
        }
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
        if let Some(arch) = &self.archive {
            if key != 5 {
                bail!("read-only archive: F5 extracts to the opposite Files panel");
            }
            if idx == 0 {
                bail!("select a member inside the archive to extract");
            }
            let Some(ch) = arch.children.get(idx - 1).cloned() else {
                bail!("nothing selected");
            };
            let dest_dir = if let Some(typed) = ctx.input.map(str::trim).filter(|s| !s.is_empty()) {
                let expanded = if let Some(rest) = typed.strip_prefix('~')
                    && (rest.is_empty() || rest.starts_with('/'))
                {
                    let home = std::env::var_os("HOME")
                        .map(PathBuf::from)
                        .unwrap_or_else(|| PathBuf::from("/"));
                    home.join(rest.trim_start_matches('/'))
                } else {
                    PathBuf::from(typed)
                };
                if expanded.is_absolute() {
                    expanded
                } else {
                    self.cwd.join(expanded)
                }
            } else {
                ctx.dest
                    .map(Path::to_path_buf)
                    .or_else(|| ctx.target_dir.map(Path::to_path_buf))
                    .ok_or_else(|| {
                        anyhow::anyhow!("open a Files folder in the other panel to extract into")
                    })?
            };
            let archive_path = arch.archive_path.clone();
            let kind = arch.kind;
            let label = format!("Extract {} → {}/", sanitize(&ch.name), short_dir(&dest_dir));
            let busy = Some(format!("arch:{}", ch.full_path));
            return Ok(Outcome::Job(JobSpec::new(label, busy, move |_jctx| {
                let msg = crate::archive::extract_member_to_dir(
                    &archive_path,
                    kind,
                    &ch.raw_path,
                    ch.is_dir,
                    &dest_dir,
                )?;
                Ok(JobEnd::Done(msg))
            })));
        }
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
                            overwrite: false,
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
                    Err(err) if err.raw_os_error() == Some(libc::EXDEV) => {
                        let (src, is_dir) = (e.path.clone(), e.is_dir && !e.is_link);
                        let label = format!("Move {name} → {}/", short_dir(&dst));
                        if !cfg!(test) {
                            return Ok(Outcome::DurableJob {
                                label,
                                spec: crate::durable_jobs::DurableSpec::Move {
                                    pairs: vec![(src, dst)],
                                    overwrite: false,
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
                if self.use_trash {
                    let trashed = move_to_trash(&e.path)?;
                    return Ok(Outcome::Done(format!(
                        "Trashed {} → {}",
                        sanitize(&e.name),
                        sanitize(&trashed.display().to_string())
                    )));
                }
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
        if self.archive.is_some() {
            None
        } else {
            Some(&self.cwd)
        }
    }

    fn viewable_path(&self, idx: usize) -> Option<PathBuf> {
        let arch = self.archive.as_ref()?;
        if idx == 0 {
            return None;
        }
        let ch = arch.children.get(idx - 1)?;
        if ch.is_dir {
            return None;
        }
        crate::archive::extract_member_to_temp(&arch.archive_path, arch.kind, &ch.raw_path, &ch.name)
            .ok()
    }

    /// Copy, move and delete take marked items (disabled inside read-only archives).
    fn multi(&self, key: u8) -> bool {
        self.archive.is_none() && matches!(key, 5 | 6 | 8)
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
        if key == 8 && self.use_trash {
            let failed: Vec<String> = entries
                .iter()
                .filter_map(|e| move_to_trash(&e.path).err().map(|err| format!("{err:#}")))
                .collect();
            if failed.is_empty() {
                return Ok(Outcome::Done(format!("Trashed {n} items")));
            }
            bail!(
                "trashed {} of {n}; left: {}",
                n - failed.len(),
                failed.join("; ")
            );
        }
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
                crate::durable_jobs::DurableSpec::Move {
                    pairs,
                    overwrite: false,
                }
            } else {
                crate::durable_jobs::DurableSpec::Copy {
                    pairs,
                    overwrite: false,
                }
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
                            Err(err) if err.raw_os_error() == Some(libc::EXDEV) => {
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
        self.use_trash = config.use_trash;
        self.editor = config.resolved_editor().0;
        changed
    }

    /// Pick up changes made elsewhere (another shell, a finished job). Not on a slow mount
    /// or inside a read-only archive.
    fn refresh_every(&self) -> Option<std::time::Duration> {
        (!self.slow && self.archive.is_none()).then(|| std::time::Duration::from_secs(2))
    }

    fn loading(&self) -> bool {
        self.loader.is_some()
    }
}

/// Percent-encode a path per the Freedesktop Trash `.trashinfo` spec (RFC 3986 path segment).
fn trash_encode_path(path: &Path) -> String {
    let mut out = String::new();
    for &b in path.as_os_str().as_encoded_bytes() {
        let keep = b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~');
        if keep {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn xdg_trash_dir() -> PathBuf {
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/tmp"))
                .join(".local/share")
        });
    data_home.join("Trash")
}

/// Move `src` to the Freedesktop XDG Trash (`$XDG_DATA_HOME/Trash`, default `~/.local/share/Trash`),
/// writing a valid `.trashinfo` metadata file and falling back to copy+remove on `EXDEV`.
pub fn move_to_trash(src: &Path) -> Result<PathBuf> {
    move_to_trash_in(src, &xdg_trash_dir())
}

pub(crate) fn move_to_trash_in(src: &Path, trash_root: &Path) -> Result<PathBuf> {
    let meta = fs::symlink_metadata(src)
        .with_context(|| format!("trash: cannot stat {}", src.display()))?;
    let is_dir = meta.is_dir() && !meta.file_type().is_symlink();
    let abs_src = if src.is_absolute() {
        src.to_path_buf()
    } else {
        std::env::current_dir()?.join(src)
    };
    let base_name = abs_src
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("cannot trash `{}`", src.display()))?;

    let files_dir = trash_root.join("files");
    let info_dir = trash_root.join("info");
    fs::create_dir_all(&files_dir)?;
    fs::create_dir_all(&info_dir)?;

    // Pick a collision-free trash name atomically by creating the `.trashinfo` file with `create_new`.
    let deletion_date = Local::now().format("%Y-%m-%dT%H:%M:%S").to_string();
    let info_body = format!(
        "[Trash Info]\nPath={}\nDeletionDate={deletion_date}\n",
        trash_encode_path(&abs_src)
    );
    let mut chosen = base_name.clone();
    let mut info_path = info_dir.join(format!("{chosen}.trashinfo"));
    let mut n = 2u32;
    loop {
        let dest = files_dir.join(&chosen);
        if !dest.exists() && fs::symlink_metadata(&dest).is_err() {
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&info_path)
            {
                Ok(mut f) => {
                    use std::io::Write;
                    f.write_all(info_body.as_bytes())?;
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
        }
        chosen = format!("{base_name}.{n}");
        info_path = info_dir.join(format!("{chosen}.trashinfo"));
        n += 1;
        if n > 10_000 {
            bail!("too many colliding entries in Trash for `{base_name}`");
        }
    }
    let dest = files_dir.join(&chosen);
    match fs::rename(&abs_src, &dest) {
        Ok(()) => Ok(dest),
        Err(err) if err.raw_os_error() == Some(libc::EXDEV) => {
            // Cross-filesystem move to Trash: copy, then remove original; roll back `.trashinfo` on failure.
            let ctx = JobCtx::detached(None);
            if let Err(e) = copy_into_place(&abs_src, &dest, &ctx) {
                let _ = fs::remove_file(&info_path);
                return Err(e);
            }
            if is_dir {
                fs::remove_dir_all(&abs_src)?;
            } else {
                fs::remove_file(&abs_src)?;
            }
            Ok(dest)
        }
        Err(e) => {
            let _ = fs::remove_file(&info_path);
            Err(e).with_context(|| format!("move {} to Trash", src.display()))
        }
    }
}

/// Parse an octal (`755`, `0644`) or symbolic (`+x`, `-x`, `u+w`, `go-rwx`, `a+r`) chmod spec.
pub fn parse_chmod_spec(spec: &str, current_mode: u32) -> Result<u32> {
    let s = spec.trim();
    if s.is_empty() {
        bail!("chmod mode cannot be empty");
    }
    // Octal (3 or 4 octal digits, e.g. `755` or `0644`).
    if (3..=4).contains(&s.len()) && s.bytes().all(|b| (b'0'..=b'7').contains(&b)) {
        let mode = u32::from_str_radix(s, 8).context("invalid octal mode")?;
        return Ok(mode & 0o7777);
    }
    // Comma-separated symbolic clauses (`u+x,go-w`, `+x`, `-w`, `go-rwx`, `a=r`).
    let mut mode = current_mode & 0o7777;
    for clause in s.split(',') {
        let clause = clause.trim();
        let Some(op_idx) = clause.find(['+', '-', '=']) else {
            bail!("invalid chmod spec `{}` (use octal like 0755 or symbolic like +x / go-rwx)", sanitize(s));
        };
        let who_part = &clause[..op_idx];
        let op = clause.as_bytes()[op_idx] as char;
        let perms_part = &clause[op_idx + 1..];
        if perms_part.is_empty() {
            bail!("missing permission bits in `{}`", sanitize(clause));
        }
        let mut who_mask = 0u32;
        if who_part.is_empty() {
            who_mask = 0o777;
        } else {
            for c in who_part.chars() {
                match c {
                    'u' => who_mask |= 0o700,
                    'g' => who_mask |= 0o070,
                    'o' => who_mask |= 0o007,
                    'a' => who_mask |= 0o777,
                    _ => bail!("invalid chmod target `{c}` in `{}`", sanitize(clause)),
                }
            }
        }
        let mut perm_bits = 0u32;
        for c in perms_part.chars() {
            match c {
                'r' => perm_bits |= 0o444,
                'w' => perm_bits |= 0o222,
                'x' => perm_bits |= 0o111,
                _ => bail!("invalid chmod bit `{c}` in `{}`", sanitize(clause)),
            }
        }
        let masked = perm_bits & who_mask;
        match op {
            '+' => mode |= masked,
            '-' => mode &= !masked,
            '=' => mode = (mode & !who_mask) | masked,
            _ => unreachable!(),
        }
    }
    Ok(mode)
}

/// Apply `chmod` (`spec`) to `path` and verify the resulting mode via `symlink_metadata`.
pub fn apply_chmod(path: &Path, spec: &str) -> Result<String> {
    let meta = fs::symlink_metadata(path)
        .with_context(|| format!("chmod: cannot stat {}", path.display()))?;
    if meta.file_type().is_symlink() {
        bail!("chmod does not change symlinks directly");
    }
    let cur = meta.permissions().mode();
    let next = parse_chmod_spec(spec, cur)?;
    fs::set_permissions(path, fs::Permissions::from_mode(next))
        .with_context(|| format!("chmod {:04o} {}", next, path.display()))?;
    // Post-verify actual filesystem mode.
    let actual = fs::symlink_metadata(path)?.permissions().mode() & 0o7777;
    if actual != next {
        bail!(
            "chmod verification mismatch: expected {:04o}, got {:04o}",
            next,
            actual
        );
    }
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    Ok(format!(
        "chmod {} → {} ({:04o})",
        sanitize(&name),
        fmt_mode(actual, meta.is_dir(), false),
        actual
    ))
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

    #[test]
    fn xdg_trash_moves_files_and_folders_with_trashinfo_and_collision_suffix() {
        let dir = tempfile::tempdir().unwrap();
        let trash = dir.path().join("Trash");
        let f1 = dir.path().join("note.txt");
        let f2_dir = dir.path().join("sub");
        fs::create_dir_all(&f2_dir).unwrap();
        let f2 = f2_dir.join("note.txt");
        fs::write(&f1, "first").unwrap();
        fs::write(&f2, "second").unwrap();

        let t1 = move_to_trash_in(&f1, &trash).unwrap();
        assert!(!f1.exists());
        assert_eq!(fs::read_to_string(&t1).unwrap(), "first");
        let info1 = fs::read_to_string(trash.join("info/note.txt.trashinfo")).unwrap();
        assert!(info1.contains("[Trash Info]") && info1.contains("DeletionDate="));

        // Second file with the same basename gets `.2` suffix and its own `.trashinfo`.
        let t2 = move_to_trash_in(&f2, &trash).unwrap();
        assert!(t2.file_name().unwrap().to_string_lossy().ends_with(".2"));
        assert!(trash.join("info/note.txt.2.trashinfo").exists());
    }

    #[test]
    fn chmod_parses_octal_and_symbolic_and_verifies_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("run.sh");
        fs::write(&script, "#!/bin/sh\necho hi\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o644)).unwrap();

        assert_eq!(parse_chmod_spec("0755", 0o644).unwrap(), 0o755);
        assert_eq!(parse_chmod_spec("+x", 0o644).unwrap(), 0o755);
        assert_eq!(parse_chmod_spec("go-rwx", 0o755).unwrap(), 0o700);
        assert!(parse_chmod_spec("999", 0o644).is_err());

        let msg = apply_chmod(&script, "+x").unwrap();
        assert!(msg.contains("0755"), "{msg}");
        let mode = fs::symlink_metadata(&script).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o755);
    }

    #[test]
    fn files_provider_browses_tar_gz_archive_and_exits_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let pkg = dir.path().join("pkg");
        fs::create_dir_all(pkg.join("docs")).unwrap();
        fs::write(pkg.join("docs/readme.md"), "# Hello Archive\n").unwrap();
        let archive = dir.path().join("bundle.tar.gz");
        let st = std::process::Command::new("tar")
            .args(["-czf"])
            .arg(&archive)
            .arg("-C")
            .arg(&pkg)
            .arg("docs")
            .status()
            .unwrap();
        assert!(st.success());

        let mut p = FilesProvider::new(dir.path()).unwrap();
        let idx = p.items().iter().position(|i| i.name == "bundle.tar.gz").unwrap();
        p.activate(idx).unwrap();
        assert!(p.title().contains("bundle.tar.gz#/"));
        assert!(p.current_dir().is_none(), "archive view is read-only");
        // Enter virtual folder `docs`
        let docs_idx = p.items().iter().position(|i| i.name == "docs").unwrap();
        p.activate(docs_idx).unwrap();
        let md_idx = p.items().iter().position(|i| i.name == "readme.md").unwrap();
        // F3 View extracts temp preview file preserving `.md` extension
        let preview = p.viewable_path(md_idx).expect("preview path");
        assert!(preview.extension().unwrap() == "md");
        assert!(fs::read_to_string(&preview).unwrap().contains("Hello Archive"));
        // Backspace -> archive root -> Backspace -> exits back to real folder
        p.back().unwrap();
        assert!(p.title().contains("bundle.tar.gz#/"));
        p.back().unwrap();
        assert_eq!(p.current_dir(), Some(dir.path()));
    }
}
