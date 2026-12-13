//! Recursive delete following a strict bulk-action rule: **measure first, show
//! the cost, then ask** (count, size, the largest things in it). Arming protects against the
//! hand; this dialog protects against the plan.
//!
//! Rules:
//! - Never follow a symlink: a link is removed, never what it points at.
//! - Never cross into another filesystem. A tree with a mount inside it (a share under
//!   /mnt/net, a USB disk) is refused at measuring time, and skipped if one appears later.
//! - Never `/`, the home folder, or a top-level folder (`/usr`, `/home`, …).
//! - Unreadable folders make the measure fail: a delete that would stop halfway is said up front.
//! - The verdict is absence: each root must be gone. Anything left is counted and named.

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::jobs::{JobCtx, JobEnd, JobSpec, human_bytes};
use crate::provider::sanitize;

/// How many of the largest files the dialog names.
const LARGEST: usize = 3;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Cost {
    pub files: u64,
    pub dirs: u64,
    /// Symlinks (removed as links; counted among `files` too).
    pub links: u64,
    pub bytes: u64,
    /// The largest files, biggest first: (path relative to its root's parent, size).
    pub largest: Vec<(String, u64)>,
}

impl Cost {
    pub fn items(&self) -> u64 {
        self.files + self.dirs
    }

    fn note_file(&mut self, shown: String, size: u64) {
        self.files += 1;
        self.bytes += size;
        if self.largest.len() < LARGEST || size > self.largest.last().map_or(0, |l| l.1) {
            self.largest.push((shown, size));
            self.largest.sort_by_key(|l| std::cmp::Reverse(l.1));
            self.largest.truncate(LARGEST);
        }
    }
}

/// What the dialog shows and the delete acts on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    /// The panel the items were in (filled in when the measure lands).
    pub side: usize,
    /// The items' keys in that panel (rows to keep busy).
    pub keys: Vec<String>,
    pub roots: Vec<PathBuf>,
    pub cost: Cost,
}

impl Plan {
    /// "Movies", or "3 items".
    pub fn what(&self) -> String {
        match self.roots.as_slice() {
            [one] => one.file_name().map_or_else(
                || one.display().to_string(),
                |n| n.to_string_lossy().into_owned(),
            ),
            many => format!("{} items", many.len()),
        }
    }
}

/// Folders that are never deleted whole from here.
pub fn guard(root: &Path) -> Result<()> {
    let norm = crate::tools::normalize_lexical_pub(root);
    let shown = sanitize(&norm.display().to_string());
    let depth = norm.components().count();
    if depth <= 2 {
        bail!("{shown} is a top-level folder; not deleting it from here");
    }
    if std::env::var_os("HOME")
        .is_some_and(|h| crate::tools::normalize_lexical_pub(Path::new(&h)) == norm)
    {
        bail!("{shown} is your home folder; not deleting it from here");
    }
    // A mount point itself: its device differs from its parent's.
    // Use `fs::metadata` on the parent so cross-device parent symlinks (e.g. /var/run -> /run)
    // do not falsely classify ordinary directories as mount points.
    if let (Ok(m), Some(Ok(pm))) = (
        std::fs::symlink_metadata(&norm),
        norm.parent().map(std::fs::metadata),
    ) && m.is_dir()
        && m.dev() != pm.dev()
    {
        bail!("{shown} is a mount point; unmount it instead");
    }
    Ok(())
}

/// Walk every root without following links or crossing filesystems.
pub fn measure(roots: &[PathBuf], ctx: &JobCtx) -> Result<Cost> {
    let mut cost = Cost::default();
    for root in roots {
        guard(root)?;
        let base = root.parent().unwrap_or(Path::new("/"));
        let meta =
            std::fs::symlink_metadata(root).with_context(|| format!("read {}", root.display()))?;
        let dev = meta.dev();
        let mut stack = vec![(root.clone(), meta)];
        while let Some((path, meta)) = stack.pop() {
            ctx.check()?;
            let shown = || {
                sanitize(
                    &path
                        .strip_prefix(base)
                        .unwrap_or(&path)
                        .display()
                        .to_string(),
                )
            };
            if meta.file_type().is_symlink() {
                cost.links += 1;
                cost.note_file(shown(), 0);
                continue;
            }
            if !meta.is_dir() {
                cost.note_file(shown(), meta.len());
                continue;
            }
            if meta.dev() != dev {
                bail!(
                    "{} is another filesystem mounted inside; unmount it first",
                    sanitize(&path.display().to_string())
                );
            }
            cost.dirs += 1;
            let rd = std::fs::read_dir(&path).with_context(|| {
                format!(
                    "cannot read {}; a delete would stop there",
                    sanitize(&path.display().to_string())
                )
            })?;
            for e in rd {
                let e = e?;
                let m = std::fs::symlink_metadata(e.path())?;
                stack.push((e.path(), m));
            }
            if cost.items().is_multiple_of(512) {
                ctx.progress(cost.items(), None);
            }
        }
    }
    Ok(cost)
}

struct Progress<'a> {
    ctx: &'a JobCtx,
    done: u64,
    total: u64,
    failed: Vec<String>,
}

/// Iterative post-order removal using dirfd-relative `openat(O_DIRECTORY|O_NOFOLLOW)` and
/// `unlinkat` (mitigates CVE-2022-21658 path-based TOCTOU races without overflowing the stack).
fn remove(root: &Path, dev: u64, p: &mut Progress) -> Result<()> {
    use std::ffi::{CStr, CString};
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;

    fn open_dir_at(parent_fd: libc::c_int, name: &CStr) -> io::Result<OwnedFd> {
        let fd = unsafe {
            libc::openat(
                parent_fd,
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            Err(io::Error::last_os_error())
        } else {
            // SAFETY: `fd` is a newly opened, valid file descriptor owned solely by us.
            Ok(unsafe { OwnedFd::from_raw_fd(fd) })
        }
    }

    fn fstat_dev(fd: libc::c_int) -> io::Result<u64> {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd, &mut st) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(st.st_dev as u64)
    }

    fn fstatat_nofollow(dir_fd: libc::c_int, name: &CStr) -> io::Result<libc::stat> {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstatat(dir_fd, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } != 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(st)
    }

    fn unlink_at(dir_fd: libc::c_int, name: &CStr, flags: libc::c_int) -> io::Result<()> {
        if unsafe { libc::unlinkat(dir_fd, name.as_ptr(), flags) } != 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn read_dir_names(dir_fd: libc::c_int) -> io::Result<Vec<CString>> {
        let dup = unsafe { libc::fcntl(dir_fd, libc::F_DUPFD_CLOEXEC, 0) };
        if dup < 0 {
            return Err(io::Error::last_os_error());
        }
        // Reset offset to 0 on the duplicated descriptor before fdopendir.
        let _ = unsafe { libc::lseek(dup, 0, libc::SEEK_SET) };
        let dp = unsafe { libc::fdopendir(dup) };
        if dp.is_null() {
            let err = io::Error::last_os_error();
            unsafe { libc::close(dup) };
            return Err(err);
        }
        let mut names = Vec::new();
        loop {
            let ent = unsafe { libc::readdir(dp) };
            if ent.is_null() {
                break;
            }
            // SAFETY: `d_name` is a NUL-terminated C string inside the dirent returned by readdir.
            let cstr = unsafe { CStr::from_ptr((*ent).d_name.as_ptr()) };
            let bytes = cstr.to_bytes();
            if bytes == b"." || bytes == b".." {
                continue;
            }
            names.push(cstr.to_owned());
        }
        unsafe { libc::closedir(dp) };
        Ok(names)
    }

    let Some(parent_path) = root.parent().filter(|pp| !pp.as_os_str().is_empty()) else {
        p.failed.push(format!("{}: missing parent directory", root.display()));
        return Ok(());
    };
    let Some(root_leaf_os) = root.file_name() else {
        p.failed.push(format!("{}: missing leaf name", root.display()));
        return Ok(());
    };
    let parent_c = CString::new(parent_path.as_os_str().as_bytes())
        .map_err(|_| anyhow::anyhow!("invalid NUL in parent path"))?;
    let root_leaf = CString::new(root_leaf_os.as_bytes())
        .map_err(|_| anyhow::anyhow!("invalid NUL in target name"))?;

    let parent_fd = {
        let fd = unsafe {
            libc::open(
                parent_c.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::NotFound {
                p.failed.push(format!("{}: {e}", root.display()));
            }
            return Ok(());
        }
        // SAFETY: `fd` was just opened by us.
        unsafe { OwnedFd::from_raw_fd(fd) }
    };

    let root_stat = match fstatat_nofollow(parent_fd.as_raw_fd(), &root_leaf) {
        Ok(st) => st,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            p.failed.push(format!("{}: {e}", root.display()));
            return Ok(());
        }
    };
    if (root_stat.st_mode & libc::S_IFMT) != libc::S_IFDIR {
        if let Err(e) = unlink_at(parent_fd.as_raw_fd(), &root_leaf, 0)
            && e.kind() != io::ErrorKind::NotFound
        {
            p.failed.push(format!("{}: {e}", root.display()));
        }
        p.done += 1;
        return Ok(());
    }

    let root_fd = match open_dir_at(parent_fd.as_raw_fd(), &root_leaf) {
        Ok(fd) => fd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            p.failed.push(format!("{}: {e}", root.display()));
            return Ok(());
        }
    };
    match fstat_dev(root_fd.as_raw_fd()) {
        Ok(d) if d == dev => {}
        Ok(_) => {
            p.failed
                .push(format!("{}: a mount appeared; skipped", root.display()));
            return Ok(());
        }
        Err(e) => {
            p.failed.push(format!("{}: {e}", root.display()));
            return Ok(());
        }
    }
    let root_entries = match read_dir_names(root_fd.as_raw_fd()) {
        Ok(v) => v,
        Err(e) => {
            p.failed.push(format!("{}: {e}", root.display()));
            return Ok(());
        }
    };

    struct DirFrame {
        fd: OwnedFd,
        leaf: CString,
        display: PathBuf,
        entries: Vec<CString>,
    }

    let mut stack = vec![DirFrame {
        fd: root_fd,
        leaf: root_leaf,
        display: root.to_path_buf(),
        entries: root_entries,
    }];

    while let Some(top) = stack.last_mut() {
        p.ctx.check()?;
        if let Some(entry_name) = top.entries.pop() {
            let cur_fd = top.fd.as_raw_fd();
            let entry_display = top
                .display
                .join(std::ffi::OsStr::from_bytes(entry_name.as_bytes()));
            let st = match fstatat_nofollow(cur_fd, &entry_name) {
                Ok(st) => st,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => {
                    p.failed.push(format!("{}: {e}", entry_display.display()));
                    continue;
                }
            };
            if (st.st_mode & libc::S_IFMT) == libc::S_IFDIR {
                match open_dir_at(cur_fd, &entry_name) {
                    Ok(child_fd) => {
                        match fstat_dev(child_fd.as_raw_fd()) {
                            Ok(d) if d == dev => {}
                            Ok(_) => {
                                p.failed.push(format!(
                                    "{}: a mount appeared; skipped",
                                    entry_display.display()
                                ));
                                continue;
                            }
                            Err(e) => {
                                p.failed.push(format!("{}: {e}", entry_display.display()));
                                continue;
                            }
                        }
                        match read_dir_names(child_fd.as_raw_fd()) {
                            Ok(children) => {
                                stack.push(DirFrame {
                                    fd: child_fd,
                                    leaf: entry_name,
                                    display: entry_display,
                                    entries: children,
                                });
                            }
                            Err(e) => {
                                p.failed.push(format!("{}: {e}", entry_display.display()));
                            }
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                    Err(e)
                        if matches!(
                            e.raw_os_error(),
                            Some(libc::ELOOP | libc::ENOTDIR)
                        ) =>
                    {
                        // Swapped from dir to symlink/file after fstatat: unlink directly.
                        if let Err(ue) = unlink_at(cur_fd, &entry_name, 0)
                            && ue.kind() != io::ErrorKind::NotFound
                        {
                            p.failed.push(format!("{}: {ue}", entry_display.display()));
                        }
                        p.done += 1;
                    }
                    Err(e) => {
                        p.failed.push(format!("{}: {e}", entry_display.display()));
                    }
                }
            } else {
                if let Err(e) = unlink_at(cur_fd, &entry_name, 0)
                    && e.kind() != io::ErrorKind::NotFound
                {
                    p.failed.push(format!("{}: {e}", entry_display.display()));
                }
                p.done += 1;
                if p.done.is_multiple_of(256) {
                    p.ctx.progress(p.done, Some(p.total));
                }
            }
        } else {
            let finished = stack.pop().unwrap();
            drop(finished.fd);
            let pfd = stack
                .last()
                .map_or(parent_fd.as_raw_fd(), |f| f.fd.as_raw_fd());
            if let Err(e) = unlink_at(pfd, &finished.leaf, libc::AT_REMOVEDIR)
                && e.kind() != io::ErrorKind::NotFound
            {
                p.failed
                    .push(format!("{}: {e}", finished.display.display()));
            }
            p.done += 1;
            if p.done.is_multiple_of(256) {
                p.ctx.progress(p.done, Some(p.total));
            }
        }
    }
    Ok(())
}

/// Delete every root. The verdict is whether they are gone.
pub fn delete(plan: &Plan, ctx: &JobCtx) -> Result<String> {
    let mut p = Progress {
        ctx,
        done: 0,
        total: plan.cost.items().max(1),
        failed: Vec::new(),
    };
    for root in &plan.roots {
        guard(root)?;
        let dev = match std::fs::symlink_metadata(root) {
            Ok(m) => m.dev(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                p.failed.push(format!("{}: {e}", root.display()));
                continue;
            }
        };
        remove(root, dev, &mut p).with_context(|| {
            format!(
                "{} of {} items deleted; the rest is still there",
                p.done,
                plan.cost.items()
            )
        })?;
    }
    let left: Vec<&PathBuf> = plan
        .roots
        .iter()
        .filter(|r| {
            !matches!(
                std::fs::symlink_metadata(r),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound
            )
        })
        .collect();
    if left.is_empty() && p.failed.is_empty() {
        let c = &plan.cost;
        return Ok(format!(
            "Deleted {}: {} files, {} folders, {}",
            sanitize(&plan.what()),
            c.files,
            c.dirs,
            human_bytes(c.bytes)
        ));
    }
    bail!(
        "{} could not be removed (first: {}); {} of {} items deleted",
        p.failed.len().max(left.len()),
        sanitize(p.failed.first().map_or("", String::as_str)),
        p.done.saturating_sub(p.failed.len() as u64),
        plan.cost.items()
    )
}

/// The measuring job: when it lands, the app opens the cost dialog.
pub fn measure_spec(roots: Vec<PathBuf>, keys: Vec<String>) -> JobSpec {
    let label = match roots.as_slice() {
        [one] => format!(
            "Measuring {}",
            sanitize(
                &one.file_name()
                    .map_or_else(String::new, |n| n.to_string_lossy().into())
            )
        ),
        many => format!("Measuring {} items", many.len()),
    };
    // The rows are busy while measured: a second F8 must not start a second measure.
    let busy = keys.clone();
    JobSpec::new(label, None, move |ctx| {
        let cost = measure(&roots, ctx)?;
        Ok(JobEnd::AskDelete(Box::new(Plan {
            side: 0,
            keys,
            roots,
            cost,
        })))
    })
    .busy_all(busy)
}

/// The delete itself, once the dialog got its D.
pub fn delete_spec(plan: Plan) -> JobSpec {
    let label = format!("Delete {}", sanitize(&plan.what()));
    let keys = plan.keys.clone();
    JobSpec::new(label, None, move |ctx| delete(&plan, ctx).map(JobEnd::Done)).busy_all(keys)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn tree() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        let t = d.path().join("a/b/tree");
        fs::create_dir_all(t.join("deep/er")).unwrap();
        fs::write(t.join("big.bin"), vec![0u8; 5000]).unwrap();
        fs::write(t.join("deep/mid.bin"), vec![0u8; 3000]).unwrap();
        fs::write(t.join("deep/er/small.txt"), "x").unwrap();
        d
    }

    #[test]
    fn the_cost_counts_everything_and_names_the_largest() {
        let d = tree();
        let root = d.path().join("a/b/tree");
        let c = measure(&[root], &JobCtx::detached(None)).unwrap();
        assert_eq!((c.files, c.dirs, c.bytes), (3, 3, 8001));
        assert_eq!(c.largest[0], ("tree/big.bin".to_string(), 5000));
        assert_eq!(c.largest[1].1, 3000);
    }

    #[test]
    fn links_are_removed_never_followed() {
        let d = tree();
        let outside = d.path().join("keep.txt");
        fs::write(&outside, "precious").unwrap();
        let root = d.path().join("a/b/tree");
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
        std::os::unix::fs::symlink(d.path(), root.join("loop")).unwrap();
        let plan = Plan {
            side: 0,
            keys: vec![],
            roots: vec![root.clone()],
            cost: measure(std::slice::from_ref(&root), &JobCtx::detached(None)).unwrap(),
        };
        assert_eq!(plan.cost.links, 2);
        let v = delete(&plan, &JobCtx::detached(None)).unwrap();
        assert!(v.starts_with("Deleted tree"), "{v}");
        assert!(!root.exists());
        assert_eq!(fs::read_to_string(&outside).unwrap(), "precious");
    }

    #[test]
    fn top_level_folders_and_home_are_refused() {
        assert!(guard(Path::new("/usr")).is_err());
        assert!(guard(Path::new("/")).is_err());
        if let Some(h) = std::env::var_os("HOME") {
            assert!(guard(Path::new(&h)).is_err());
        }
    }

    #[test]
    fn a_cancelled_delete_says_how_far_it_got() {
        let d = tree();
        let root = d.path().join("a/b/tree");
        for i in 0..600 {
            fs::write(root.join(format!("f{i}")), "x").unwrap();
        }
        let cost = measure(std::slice::from_ref(&root), &JobCtx::detached(None)).unwrap();
        let plan = Plan {
            side: 0,
            keys: vec![],
            roots: vec![root.clone()],
            cost,
        };
        // Cancel once progress reports 256 items done.
        let err = delete(&plan, &JobCtx::detached(Some(256))).unwrap_err();
        assert!(format!("{err:#}").contains("still there"), "{err:#}");
        assert!(root.exists(), "stopped before the end");
    }
}
