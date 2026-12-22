//! Path safety guards, protected target rules, `/proc` identity checks, and safe I/O helpers.

use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::caps::output_within;
use crate::provider::sanitize;

const PROTECTED_UNITS: [&str; 21] = [
    "sshd",
    "ssh",
    "systemd-journald",
    "dbus",
    "dbus-broker",
    "systemd-udevd",
    "systemd-logind",
    "init",
    "networkmanager",
    "networking",
    "systemd-networkd",
    "polkit",
    "systemd-resolved",
    // macOS critical launchd daemons
    "com.apple.windowserver",
    "com.apple.loginwindow",
    "com.apple.opendirectoryd",
    "com.apple.launchd",
    "com.apple.configd",
    "com.apple.fseventsd",
    "com.apple.securityd",
    "com.openssh.sshd",
];

const PROTECTED_DAEMON_COMMS: [&str; 15] = [
    "init",
    "systemd",
    "launchd",
    "windowserver",
    "loginwindow",
    "sshd",
    "systemd-journal",
    "systemd-logind",
    "systemd-udevd",
    "systemd-resolve",
    "systemd-network",
    "dbus-daemon",
    "dbus-broker",
    "polkitd",
    "networkmanager",
];

const PROTECTED_DIR_PREFIXES: [&str; 18] = [
    "/etc",
    "/private/etc",
    "/System",
    "/Library/LaunchDaemons",
    "/Library/LaunchAgents",
    "/private/var/root",
    "/private/var/db",
    "/boot",
    "/proc",
    "/sys",
    "/dev",
    "/usr",
    "/bin",
    "/sbin",
    "/lib",
    "/lib64",
    "/root",
    "/run",
];

const PROTECTED_K8S_NAMESPACES: [&str; 3] = ["kube-system", "kube-public", "kube-node-lease"];

static NEXT_APPROVAL_SEQ: AtomicU64 = AtomicU64::new(1);

pub(super) fn next_approval_id() -> String {
    let seq = NEXT_APPROVAL_SEQ.fetch_add(1, Ordering::Relaxed);
    let ts = chrono::Utc::now().timestamp_millis();
    format!("gate-{seq}-{ts:x}")
}

pub(super) fn home_dir() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        return Some(p);
    }
    passwd_home_dir()
}

/// Thread-safe `getpwuid_r` fallback for when `HOME` is unset (e.g. stripped `sudo` or minimal env).
fn passwd_home_dir() -> Option<PathBuf> {
    use std::ffi::CStr;
    use std::os::unix::ffi::OsStrExt;
    let mut pwd = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut buf = vec![0u8; 4096];
    let mut res: *mut libc::passwd = std::ptr::null_mut();
    // SAFETY: valid writable buffers passed to POSIX `getpwuid_r` for the current effective UID.
    let rc = unsafe {
        libc::getpwuid_r(
            libc::geteuid(),
            pwd.as_mut_ptr(),
            buf.as_mut_ptr().cast::<libc::c_char>(),
            buf.len(),
            &mut res,
        )
    };
    if rc != 0 || res.is_null() {
        return None;
    }
    // SAFETY: `getpwuid_r` returned 0 with non-null `res`, so `pwd` is initialized and `pw_dir`
    // points into `buf` until `buf` is dropped.
    let dir_ptr = unsafe { (*res).pw_dir };
    if dir_ptr.is_null() {
        return None;
    }
    let bytes = unsafe { CStr::from_ptr(dir_ptr) }.to_bytes();
    let path = PathBuf::from(std::ffi::OsStr::from_bytes(bytes));
    path.is_absolute().then_some(path)
}

/// Normalize a path lexically (resolving `.` and `..`) against `base` without requiring existence.
pub fn resolve_path(raw: &str, base: &Path) -> PathBuf {
    let expanded = if raw == "~" {
        home_dir().unwrap_or_else(|| PathBuf::from("/"))
    } else if let Some(rest) = raw.strip_prefix("~/") {
        home_dir().unwrap_or_else(|| PathBuf::from("/")).join(rest)
    } else {
        let p = PathBuf::from(raw);
        if p.is_absolute() { p } else { base.join(p) }
    };
    normalize_lexical(&expanded)
}

pub fn normalize_lexical_pub(path: &Path) -> PathBuf {
    normalize_lexical(path)
}

pub(super) fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from("/")
    } else {
        out
    }
}

/// Canonicalize the deepest existing ancestor (or the path itself) and re-attach remaining
/// non-existent tail components so symlinked ancestors (e.g. `work/etc_link -> /etc`) are caught.
pub(super) fn canonicalize_existing_prefix(path: &Path) -> PathBuf {
    let norm = normalize_lexical(path);
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = norm.as_path();
    loop {
        if let Ok(canon) = fs::canonicalize(cur) {
            let mut resolved = canon;
            for part in tail.into_iter().rev() {
                resolved.push(part);
            }
            return normalize_lexical(&resolved);
        }
        match (cur.file_name(), cur.parent()) {
            (Some(name), Some(parent)) if parent != cur => {
                tail.push(name.to_os_string());
                cur = parent;
            }
            _ => return norm,
        }
    }
}

/// Produce normalized path spellings that collapse macOS APFS firmlink (`/System/Volumes/Data/...`)
/// and `/private/{etc,var,tmp}` aliases so path-policy checks cannot be bypassed by alternate spellings.
fn platform_alias_spellings(norm: &Path) -> Vec<PathBuf> {
    let mut out = vec![norm.to_path_buf()];
    if let Ok(rest) = norm.strip_prefix("/System/Volumes/Data") {
        let stripped = Path::new("/").join(rest);
        if !out.contains(&stripped) {
            out.push(stripped);
        }
    }
    let snapshot = out.clone();
    for p in snapshot {
        for (priv_prefix, canon_prefix) in [
            ("/private/etc", "/etc"),
            ("/private/var", "/var"),
            ("/private/tmp", "/tmp"),
        ] {
            if let Ok(rest) = p.strip_prefix(priv_prefix) {
                let mapped = Path::new(canon_prefix).join(rest);
                if !out.contains(&mapped) {
                    out.push(mapped);
                }
            }
        }
    }
    out
}

/// Case-insensitive path prefix helper used on case-insensitive volumes (macOS APFS default).
#[cfg(not(target_os = "macos"))]
fn path_eq_or_starts_with(path: &Path, base: &Path) -> bool {
    path == base || path.starts_with(base)
}

#[cfg(target_os = "macos")]
fn path_eq_or_starts_with(path: &Path, base: &Path) -> bool {
    if path == base || path.starts_with(base) {
        return true;
    }
    let p_comps: Vec<String> = path
        .components()
        .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
        .collect();
    let b_comps: Vec<String> = base
        .components()
        .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
        .collect();
    p_comps.len() >= b_comps.len() && p_comps[..b_comps.len()] == b_comps[..]
}

/// Return Rusty's own config, state, and data directories (including the legacy `drax-commander`
/// folder that `move_old_folders` migrates at startup) so Agent mutating tools can never rewrite
/// `config.toml` or tamper with the audit log.
fn app_private_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let add_xdg = |dirs: &mut Vec<PathBuf>, env_key: &str, home_sub: &[&str]| {
        for app_name in ["rusty-commander", "drax-commander"] {
            if let Some(base) = std::env::var_os(env_key)
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
            {
                let p = normalize_lexical(&base.join(app_name));
                if !dirs.contains(&p) {
                    dirs.push(p);
                }
            }
            if let Some(h) = home_dir() {
                let mut p = h;
                for seg in home_sub {
                    p.push(seg);
                }
                p.push(app_name);
                let p = normalize_lexical(&p);
                if !dirs.contains(&p) {
                    dirs.push(p);
                }
            }
        }
    };
    add_xdg(&mut dirs, "XDG_CONFIG_HOME", &[".config"]);
    add_xdg(&mut dirs, "XDG_STATE_HOME", &[".local", "state"]);
    add_xdg(&mut dirs, "XDG_DATA_HOME", &[".local", "share"]);
    dirs
}

/// Pre-create Rusty's config and state directories with mode `0700` at interactive startup so
/// `fs::canonicalize` resolves every case-variant spelling on case-insensitive filesystems (APFS).
pub fn ensure_app_private_dirs() {
    if let Some(cfg_dir) = crate::config::default_path().parent() {
        let _ = crate::audit::ensure_private_dir(cfg_dir, false);
    }
    if let Some(state_dir) = crate::audit::default_path()
        .as_deref()
        .and_then(Path::parent)
    {
        let _ = crate::audit::ensure_private_dir(state_dir, false);
    }
}

/// Check if a single normalized path sits on the protected deny list.
pub(super) fn check_single_protected_path(norm: &Path) -> Option<String> {
    for candidate in platform_alias_spellings(norm) {
        if candidate == Path::new("/") {
            return Some("root filesystem `/` is protected".into());
        }
        if let Some(h) = home_dir() {
            let nh = normalize_lexical(&h);
            if candidate == nh
                || fs::canonicalize(&h)
                    .ok()
                    .is_some_and(|ch| candidate == ch)
            {
                return Some(format!("home directory `{}` is protected", norm.display()));
            }
        }
        for app_dir in app_private_dirs() {
            // Bidirectional containment: deny modifying either inside `app_dir` OR an ancestor
            // directory (such as `~/.config` or `~/.local/state`) that contains `app_dir`, so a
            // recursive copy/move/delete on the parent cannot overwrite `config.toml` or audit logs.
            let mut app_forms = platform_alias_spellings(&app_dir);
            if let Ok(cd) = fs::canonicalize(&app_dir) {
                for f in platform_alias_spellings(&cd) {
                    if !app_forms.contains(&f) {
                        app_forms.push(f);
                    }
                }
            }
            for af in &app_forms {
                if path_eq_or_starts_with(&candidate, af)
                    || path_eq_or_starts_with(af, &candidate)
                {
                    return Some(format!(
                        "rusty-commander config/state path `{}` is protected from Agent modification",
                        norm.display()
                    ));
                }
            }
        }
        for prefix in PROTECTED_DIR_PREFIXES {
            let pp = Path::new(prefix);
            if path_eq_or_starts_with(&candidate, pp) {
                return Some(format!(
                    "system path `{}` is on the protected-target deny list",
                    norm.display()
                ));
            }
        }
    }
    None
}

fn is_sensitive_filename(name_lower: &str) -> bool {
    if matches!(
        name_lower,
        ".env"
            | ".netrc"
            | ".pgpass"
            | ".my.cnf"
            | ".vault-token"
            | ".npmrc"
            | ".pypirc"
            | ".git-credentials"
            | ".lesshst"
            | ".bash_history"
            | ".zsh_history"
            | ".sh_history"
            | ".python_history"
            | ".node_repl_history"
            | ".psql_history"
            | ".mysql_history"
            | ".sqlite_history"
            | ".gdb_history"
    ) {
        return true;
    }
    if name_lower.starts_with(".env.")
        && !matches!(
            name_lower,
            ".env.example" | ".env.sample" | ".env.template" | ".env.dist"
        )
    {
        return true;
    }
    name_lower.starts_with('.') && name_lower.ends_with("_history")
}

fn check_single_sensitive_read_path(norm: &Path) -> Option<String> {
    let aliases = platform_alias_spellings(norm);
    for candidate in &aliases {
        let s = candidate.to_string_lossy();
        let s_lower = s.to_ascii_lowercase();
        // Kernel / system credential stores.
        if matches!(
            s_lower.as_str(),
            "/etc/shadow"
                | "/etc/gshadow"
                | "/etc/sudoers"
                | "/etc/master.passwd"
                | "/proc/kcore"
        ) || path_eq_or_starts_with(candidate, Path::new("/etc/sudoers.d"))
            || (path_eq_or_starts_with(candidate, Path::new("/etc/ssh"))
                && candidate.file_name().is_some_and(|n| {
                    n.to_string_lossy()
                        .to_ascii_lowercase()
                        .starts_with("ssh_host_")
                }))
            || (candidate.starts_with("/proc")
                && candidate
                    .file_name()
                    .is_some_and(|n| n == "environ" || n == "mem"))
        {
            return Some(format!(
                "sensitive system secret path `{}` cannot be read by the Agent",
                norm.display()
            ));
        }
        // High-risk secret dotfiles / shell histories at any directory depth.
        if let Some(fname) = candidate.file_name() {
            let lower = fname.to_string_lossy().to_ascii_lowercase();
            if is_sensitive_filename(&lower) {
                return Some(format!(
                    "sensitive credential/history file `{}` cannot be read by the Agent",
                    norm.display()
                ));
            }
        }
    }
    // User credential directories, cloud CLI stores, keychains, and Trash dirs under $HOME.
    if let Some(h) = home_dir() {
        let mut bases = platform_alias_spellings(&normalize_lexical(&h));
        if let Ok(ch) = fs::canonicalize(&h) {
            for f in platform_alias_spellings(&ch) {
                if !bases.contains(&f) {
                    bases.push(f);
                }
            }
        }
        const SECRET_SUBPATHS: [&str; 25] = [
            ".ssh",
            ".gnupg",
            ".aws",
            ".kube",
            ".docker/config.json",
            ".cargo/credentials",
            ".cargo/credentials.toml",
            ".netrc",
            ".npmrc",
            ".pypirc",
            ".git-credentials",
            ".config/gh",
            ".config/git/credentials",
            ".config/gcloud",
            ".azure",
            ".oci",
            ".config/rclone",
            ".terraform.d",
            ".gem/credentials",
            ".config/doctl",
            ".zsh_sessions",
            "Library/Keychains",
            "Library/Application Support/com.apple.TCC",
            ".Trash",
            ".local/share/Trash",
        ];
        for candidate in &aliases {
            for base in &bases {
                for rel in SECRET_SUBPATHS {
                    let target = base.join(rel);
                    if path_eq_or_starts_with(candidate, &target) {
                        return Some(format!(
                            "sensitive credential path `{}` cannot be read by the Agent",
                            norm.display()
                        ));
                    }
                }
            }
        }
    }
    // Also deny reading $XDG_DATA_HOME/Trash (so trashed credentials can never be read back).
    if let Some(xdg_data) = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        let trash = normalize_lexical(&xdg_data.join("Trash"));
        for candidate in &aliases {
            if path_eq_or_starts_with(candidate, &trash) {
                return Some(format!(
                    "sensitive trash path `{}` cannot be read by the Agent",
                    norm.display()
                ));
            }
        }
    }
    // Rusty's own config/state/audit dirs can hold session history and MCP settings.
    for app_dir in app_private_dirs() {
        let mut app_forms = platform_alias_spellings(&app_dir);
        if let Ok(cd) = fs::canonicalize(&app_dir) {
            for f in platform_alias_spellings(&cd) {
                if !app_forms.contains(&f) {
                    app_forms.push(f);
                }
            }
        }
        for candidate in &aliases {
            for af in &app_forms {
                if path_eq_or_starts_with(candidate, af) {
                    return Some(format!(
                        "rusty-commander private config/state path `{}` cannot be read by the Agent",
                        norm.display()
                    ));
                }
            }
        }
    }
    None
}

/// Hard-deny reading or searching high-risk credential/secret files so they can never be
/// exfiltrated to an external LLM endpoint (including via symlinks).
pub(super) fn sensitive_read_path_reason(path: &Path) -> Option<String> {
    let norm = normalize_lexical(path);
    if let Some(why) = check_single_sensitive_read_path(&norm) {
        return Some(why);
    }
    let real = canonicalize_existing_prefix(&norm);
    if real != norm
        && let Some(why) = check_single_sensitive_read_path(&real)
    {
        return Some(format!(
            "{why} (resolved via symlink from `{}`)",
            norm.display()
        ));
    }
    None
}

pub(crate) fn protected_path_reason(path: &Path) -> Option<String> {
    let norm = normalize_lexical(path);
    if let Some(why) = check_single_protected_path(&norm) {
        return Some(why);
    }
    let real = canonicalize_existing_prefix(&norm);
    if real != norm
        && let Some(why) = check_single_protected_path(&real)
    {
        return Some(format!(
            "{why} (resolved via symlink from `{}`)",
            norm.display()
        ));
    }
    // Also inspect a dangling final symlink's target so writing/copying through it cannot hit `/etc`.
    if let Ok(meta) = fs::symlink_metadata(&norm)
        && meta.file_type().is_symlink()
        && let Ok(target) = fs::read_link(&norm)
    {
        let resolved_target = if target.is_absolute() {
            normalize_lexical(&target)
        } else {
            normalize_lexical(&norm.parent().unwrap_or(Path::new("/")).join(target))
        };
        let real_target = canonicalize_existing_prefix(&resolved_target);
        if let Some(why) = check_single_protected_path(&resolved_target)
            .or_else(|| check_single_protected_path(&real_target))
        {
            return Some(format!("{why} (symlink target of `{}`)", norm.display()));
        }
    }
    None
}

pub(super) fn is_not_found(res: &std::io::Result<fs::Metadata>) -> bool {
    matches!(res, Err(e) if e.kind() == std::io::ErrorKind::NotFound)
}

pub(super) fn is_same_file(a: &Path, b: &Path) -> bool {
    if normalize_lexical(a) == normalize_lexical(b) {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(ma), Ok(mb)) = (fs::metadata(a), fs::metadata(b))
            && ma.dev() == mb.dev()
            && ma.ino() == mb.ino()
        {
            return true;
        }
    }
    false
}

/// Read up to `max_bytes` from a regular file (never hangs on FIFOs or OOMs on huge files).
pub(super) fn read_bounded_file(path: &Path, max_bytes: usize) -> Result<(Vec<u8>, bool), String> {
    use std::io::Read;
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NONBLOCK);
    }
    let file = opts
        .open(path)
        .map_err(|e| format!("cannot open `{}`: {e}", path.display()))?;
    // On macOS, re-check the kernel-resolved fd path via `fcntl(F_GETPATH)` so APFS firmlinks,
    // `/.vol/<dev>/<ino>` volfs aliases, and Unicode case-variants can never bypass the deny list.
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        let mut path_buf = [0u8; libc::PATH_MAX as usize];
        // SAFETY: `path_buf` has `PATH_MAX` bytes as required by `F_GETPATH`.
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETPATH, path_buf.as_mut_ptr()) } == 0 {
            let nul = path_buf
                .iter()
                .position(|&b| b == 0)
                .unwrap_or(path_buf.len());
            let fd_path = PathBuf::from(String::from_utf8_lossy(&path_buf[..nul]).into_owned());
            if let Some(why) = sensitive_read_path_reason(&fd_path) {
                return Err(format!("SENSITIVE_PATH: {why}"));
            }
        }
    }
    let meta = file
        .metadata()
        .map_err(|e| format!("cannot stat `{}`: {e}", path.display()))?;
    if !meta.file_type().is_file() {
        return Err(format!("`{}` is not a regular file", path.display()));
    }
    let mut buf = Vec::with_capacity((meta.len() as usize).min(max_bytes + 1).min(65_536));
    file.take((max_bytes + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|e| format!("cannot read `{}`: {e}", path.display()))?;
    let truncated = buf.len() > max_bytes;
    if truncated {
        buf.truncate(max_bytes);
    }
    Ok((buf, truncated))
}

/// Write bytes safely: refuses symlinks and special files (FIFOs/devices/sockets),
/// uses atomic `create_new` when `!overwrite`, and opens with `O_NOFOLLOW | O_NONBLOCK`.
pub(crate) fn write_file_safely(path: &Path, bytes: &[u8], overwrite: bool) -> std::io::Result<()> {
    use std::io::Write;
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(std::io::Error::other("refusing to write through a symlink"));
        }
        if meta.is_dir() {
            return Err(std::io::Error::other("target is a directory"));
        }
        if !meta.file_type().is_file() {
            return Err(std::io::Error::other(
                "refusing to write to a special file (FIFO/device/socket)",
            ));
        }
        if !overwrite {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "target already exists",
            ));
        }
    }
    let mut opts = fs::OpenOptions::new();
    opts.write(true);
    if overwrite {
        opts.create(true).truncate(true);
    } else {
        opts.create_new(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut f = opts.open(path)?;
    let fd_meta = f.metadata()?;
    if !fd_meta.file_type().is_file() {
        return Err(std::io::Error::other(
            "refusing to write to a non-regular file",
        ));
    }
    f.write_all(bytes)
}

pub(super) const MAX_COPY_TREE_ITEMS: u64 = 50_000;

/// Copy a regular file with full hardening:
/// - Opens source with `O_NOFOLLOW | O_NONBLOCK` and verifies `fstat().is_file()`.
/// - Strips setuid/setgid bits (`mode & !0o6000`).
/// - Writes into an `O_CREAT | O_EXCL | O_NOFOLLOW` random sibling temp file.
/// - On macOS, preserves extended attributes (`com.apple.quarantine`, Finder tags) via
///   `fcopyfile(..., COPYFILE_XATTR)` before re-applying the stripped mode.
/// - Finalizes atomically without overwriting when `!overwrite`.
pub(super) fn copy_file_hardened(
    src: &Path,
    dst: &Path,
    overwrite: bool,
) -> std::io::Result<u64> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let mut src_f = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(src)?;
    let src_meta = src_f.metadata()?;
    if !src_meta.file_type().is_file() {
        return Err(std::io::Error::other(format!(
            "refusing to copy non-regular source `{}`",
            src.display()
        )));
    }
    let expected = src_meta.len();
    let safe_mode = src_meta.permissions().mode() & !0o6000;

    if let Ok(dm) = fs::symlink_metadata(dst) {
        if dm.file_type().is_symlink() {
            return Err(std::io::Error::other(format!(
                "refusing to copy onto destination symlink `{}`",
                dst.display()
            )));
        }
        if dm.is_dir() {
            return Err(std::io::Error::other(format!(
                "destination `{}` is a directory",
                dst.display()
            )));
        }
        if !overwrite {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!("destination `{}` already exists", dst.display()),
            ));
        }
    }

    let base_name = dst
        .file_name()
        .map_or_else(|| "cp".into(), |n| n.to_string_lossy().into_owned());
    let mut tmp_dst = None;
    let mut dst_f = None;
    let pid = std::process::id();
    for _ in 0..16 {
        let seq = NEXT_APPROVAL_SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let cand = dst.with_file_name(format!(".{base_name}.rusty-cp-{pid}-{seq:x}-{nanos:x}.tmp"));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(safe_mode & 0o777)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&cand)
        {
            Ok(f) => {
                tmp_dst = Some(cand);
                dst_f = Some(f);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    let (tmp_dst, mut dst_f) = match (tmp_dst, dst_f) {
        (Some(p), Some(f)) => (p, f),
        _ => {
            return Err(std::io::Error::other(
                "could not allocate unique temp file for hardened copy",
            ));
        }
    };

    let copied = match std::io::copy(&mut src_f, &mut dst_f) {
        Ok(n) => n,
        Err(e) => {
            let _ = fs::remove_file(&tmp_dst);
            return Err(e);
        }
    };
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
        // Preserve com.apple.quarantine and Finder xattrs on macOS without copying mode bits.
        // SAFETY: both descriptors are open regular files; NULL state is allowed by copyfile(3).
        let _ = unsafe {
            fcopyfile(
                src_f.as_raw_fd(),
                dst_f.as_raw_fd(),
                std::ptr::null_mut(),
                COPYFILE_XATTR,
            )
        };
    }
    let _ = dst_f.set_permissions(fs::Permissions::from_mode(safe_mode));
    drop(dst_f);
    if copied != expected {
        let _ = fs::remove_file(&tmp_dst);
        return Err(std::io::Error::other(format!(
            "copy size mismatch ({copied} != {expected})"
        )));
    }
    let fin = if overwrite {
        fs::rename(&tmp_dst, dst)
    } else {
        // Atomic no-overwrite finalize: `hard_link` fails with EEXIST if `dst` appeared concurrently.
        fs::hard_link(&tmp_dst, dst).and_then(|()| fs::remove_file(&tmp_dst))
    };
    if let Err(e) = fin {
        let _ = fs::remove_file(&tmp_dst);
        return Err(e);
    }
    Ok(copied)
}

/// Measure a directory tree without following symlinks or crossing mount boundaries.
/// Returns `(files_and_links, dirs, bytes)`. Rejects special files and sensitive credential paths.
pub(super) fn measure_copy_tree(root: &Path) -> Result<(u64, u64, u64), String> {
    use std::os::unix::fs::MetadataExt;

    if let Some(why) = sensitive_read_path_reason(root) {
        return Err(why);
    }
    let root_meta = fs::symlink_metadata(root)
        .map_err(|e| format!("cannot inspect `{}`: {e}", root.display()))?;
    if !root_meta.is_dir() || root_meta.file_type().is_symlink() {
        return Err(format!("`{}` is not a regular directory", root.display()));
    }
    let dev = root_meta.dev();
    let mut files = 0u64;
    let mut dirs = 0u64;
    let mut bytes = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        dirs += 1;
        if files + dirs > MAX_COPY_TREE_ITEMS {
            return Err(format!(
                "source directory exceeds safety cap of {MAX_COPY_TREE_ITEMS} items"
            ));
        }
        let rd = fs::read_dir(&dir).map_err(|e| format!("cannot read `{}`: {e}", dir.display()))?;
        for entry in rd {
            let entry = entry.map_err(|e| format!("read entry in `{}`: {e}", dir.display()))?;
            let path = entry.path();
            if let Some(why) = sensitive_read_path_reason(&path) {
                return Err(why);
            }
            let meta = fs::symlink_metadata(&path)
                .map_err(|e| format!("stat `{}`: {e}", path.display()))?;
            let ft = meta.file_type();
            if ft.is_symlink() {
                files += 1;
            } else if ft.is_dir() {
                if meta.dev() != dev {
                    return Err(format!(
                        "`{}` crosses into another mounted filesystem",
                        path.display()
                    ));
                }
                stack.push(path);
            } else if ft.is_file() {
                files += 1;
                bytes = bytes.saturating_add(meta.len());
            } else {
                return Err(format!(
                    "`{}` is a special file (FIFO/socket/device); refusing recursive copy",
                    path.display()
                ));
            }
        }
    }
    Ok((files, dirs, bytes))
}

/// Recursively copy `src` into `dst` without following symlinks, crossing mounts, copying FIFOs,
/// touching sensitive credential files, or overwriting protected target paths.
/// Returns `(files_and_links_copied, bytes_copied)`.
pub(super) fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;

    if let Some(why) = protected_path_reason(dst) {
        return Err(std::io::Error::other(why));
    }
    if let Some(why) = sensitive_read_path_reason(src) {
        return Err(std::io::Error::other(why));
    }
    let root_meta = fs::symlink_metadata(src)?;
    if !root_meta.is_dir() || root_meta.file_type().is_symlink() {
        return Err(std::io::Error::other("source is not a regular directory"));
    }
    if let Ok(dm) = fs::symlink_metadata(dst)
        && dm.file_type().is_symlink()
    {
        return Err(std::io::Error::other(
            "refusing to copy into a destination symlink",
        ));
    }
    let dev = root_meta.dev();
    fs::create_dir_all(dst)?;
    let mut files = 0u64;
    let mut dirs = 1u64;
    let mut bytes = 0u64;
    let mut stack = vec![(src.to_path_buf(), dst.to_path_buf())];
    while let Some((cur_src, cur_dst)) = stack.pop() {
        for entry in fs::read_dir(&cur_src)? {
            let entry = entry?;
            let from = entry.path();
            let to = cur_dst.join(entry.file_name());
            if let Some(why) = protected_path_reason(&to) {
                return Err(std::io::Error::other(why));
            }
            if let Some(why) = sensitive_read_path_reason(&from) {
                return Err(std::io::Error::other(why));
            }
            let meta = fs::symlink_metadata(&from)?;
            let ft = meta.file_type();
            if files + dirs >= MAX_COPY_TREE_ITEMS {
                return Err(std::io::Error::other(format!(
                    "copy exceeded safety cap of {MAX_COPY_TREE_ITEMS} items"
                )));
            }
            if ft.is_symlink() {
                let target = fs::read_link(&from)?;
                if fs::symlink_metadata(&to).is_ok() {
                    let _ = fs::remove_file(&to);
                }
                std::os::unix::fs::symlink(target, &to)?;
                files += 1;
            } else if ft.is_dir() {
                if meta.dev() != dev {
                    return Err(std::io::Error::other(format!(
                        "`{}` crosses into another mounted filesystem",
                        from.display()
                    )));
                }
                if let Ok(tm) = fs::symlink_metadata(&to)
                    && tm.file_type().is_symlink()
                {
                    return Err(std::io::Error::other(format!(
                        "refusing to traverse destination symlink `{}`",
                        to.display()
                    )));
                }
                fs::create_dir_all(&to)?;
                dirs += 1;
                stack.push((from, to));
            } else if ft.is_file() {
                if let Ok(tm) = fs::symlink_metadata(&to)
                    && tm.file_type().is_symlink()
                {
                    fs::remove_file(&to)?;
                }
                let copied = copy_file_hardened(&from, &to, true)?;
                files += 1;
                bytes = bytes.saturating_add(copied);
            } else {
                return Err(std::io::Error::other(format!(
                    "refusing to copy special file `{}`",
                    from.display()
                )));
            }
        }
    }
    Ok((files, bytes))
}

pub(super) fn is_protected_unit(unit: &str) -> bool {
    let lower = unit.trim().to_ascii_lowercase();
    // Never allow stopping/restarting systemd targets (e.g. reboot.target, poweroff.target).
    if lower.ends_with(".target") {
        return true;
    }
    let without_type = [
        ".service", ".socket", ".target", ".timer", ".path", ".mount", ".scope", ".slice",
    ]
    .iter()
    .find_map(|ext| lower.strip_suffix(ext))
    .unwrap_or(lower.as_str());
    let base = without_type
        .split_once('@')
        .map_or(without_type, |(prefix, _)| prefix);
    PROTECTED_UNITS.contains(&base)
}

pub(super) fn valid_unit_name(unit: &str) -> bool {
    !unit.is_empty()
        && unit.len() <= 128
        && !unit.starts_with('-')
        && unit
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '@'))
}

pub(super) fn valid_container_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && !id.starts_with('-')
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

pub(super) fn valid_k8s_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 253
        && !name.starts_with('-')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

pub(super) fn valid_k8s_context(ctx: &str) -> bool {
    !ctx.is_empty()
        && ctx.len() <= 253
        && !ctx.starts_with('-')
        && !ctx.chars().any(|c| c.is_control() || c.is_whitespace())
}

pub(super) fn is_protected_k8s_namespace(ns: &str) -> bool {
    let lower = ns.trim().to_ascii_lowercase();
    PROTECTED_K8S_NAMESPACES.iter().any(|p| *p == lower)
}

pub(super) fn kubectl_run(context: Option<&str>, args: &[&str], timeout: Duration) -> Result<String, String> {
    let mut cmd = Command::new("kubectl");
    if let Some(c) = context {
        cmd.args(["--context", c]);
    }
    cmd.args(args);
    match output_within(&mut cmd, timeout) {
        Ok(o) if o.status.success() => Ok(String::from_utf8_lossy(&o.stdout).into_owned()),
        Ok(o) => {
            let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
            let out = String::from_utf8_lossy(&o.stdout).trim().to_string();
            Err(if !err.is_empty() {
                err
            } else if !out.is_empty() {
                out
            } else {
                format!("kubectl exited with {}", o.status)
            })
        }
        Err(e) => Err(e.to_string()),
    }
}


// --------------------------------------------------------------------------- //
// Lightweight /proc helpers for verified PID + start_time & ancestor protection
// --------------------------------------------------------------------------- //

#[derive(Clone, Debug)]
pub(super) struct ProcEntry {
    pub(super) pid: u32,
    pub(super) ppid: u32,
    pub(super) state: char,
    pub(super) start_time: String,
    pub(super) name: String,
    pub(super) rss_mb: u64,
}

#[cfg(not(target_os = "macos"))]
pub(super) fn read_proc_identity(pid: u32) -> Option<ProcEntry> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let open = stat.find('(')?;
    let close = stat.rfind(')')?;
    let name = stat[open + 1..close].to_string();
    let fields: Vec<&str> = stat[close + 2..].split_whitespace().collect();
    // fields[0]=state, [1]=ppid, [19]=starttime (22nd field overall), [21]=rss pages (24th)
    let state = fields.first()?.chars().next().unwrap_or('?');
    let ppid: u32 = fields.get(1)?.parse().ok()?;
    let start_time = (*fields.get(19)?).to_string();
    let rss_pages: u64 = fields.get(21).and_then(|s| s.parse().ok()).unwrap_or(0);
    let rss_mb = (rss_pages * 4096) / (1024 * 1024);
    Some(ProcEntry {
        pid,
        ppid,
        state,
        start_time,
        name,
        rss_mb,
    })
}

#[cfg(target_os = "macos")]
pub(super) fn read_proc_identity(pid: u32) -> Option<ProcEntry> {
    let mut cmd = Command::new("/bin/ps");
    cmd.env("LC_ALL", "C")
        .env("TZ", "UTC0")
        .args([
            "-p",
            &pid.to_string(),
            "-o",
            "pid=,ppid=,uid=,state=,pcpu=,rss=,lstart=,command=",
        ]);
    let out = output_within(&mut cmd, Duration::from_secs(2)).ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let (st, _, _, _, mem, lstart) = text
        .lines()
        .find_map(crate::provider::processes::parse_macos_ps_line)?;
    Some(ProcEntry {
        pid: st.pid,
        ppid: st.ppid,
        state: st.state,
        start_time: lstart,
        name: st.comm,
        rss_mb: mem / (1024 * 1024),
    })
}

#[cfg(not(target_os = "macos"))]
pub(super) fn list_proc_entries() -> Vec<ProcEntry> {
    let Ok(rd) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    rd.flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
        .filter_map(read_proc_identity)
        .collect()
}

#[cfg(target_os = "macos")]
pub(super) fn list_proc_entries() -> Vec<ProcEntry> {
    let mut cmd = Command::new("/bin/ps");
    cmd.env("LC_ALL", "C")
        .env("TZ", "UTC0")
        .args(["-axo", "pid=,ppid=,uid=,state=,pcpu=,rss=,lstart=,command="]);
    let Ok(out) = output_within(&mut cmd, Duration::from_secs(4)) else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines()
        .filter_map(crate::provider::processes::parse_macos_ps_line)
        .map(|(st, _, _, _, mem, lstart)| ProcEntry {
            pid: st.pid,
            ppid: st.ppid,
            state: st.state,
            start_time: lstart,
            name: st.comm,
            rss_mb: mem / (1024 * 1024),
        })
        .collect()
}

#[cfg(not(target_os = "macos"))]
fn read_proc_tgid(pid: u32) -> Option<u32> {
    let status = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("Tgid:") {
            return rest.trim().parse().ok();
        }
    }
    None
}

#[cfg(target_os = "macos")]
fn read_proc_tgid(_pid: u32) -> Option<u32> {
    None
}

pub(super) fn protected_pid_reason(pid: u32) -> Option<String> {
    if pid <= 1 {
        return Some(format!(
            "PID {pid} (init) is protected and cannot be signaled"
        ));
    }
    if pid == 2 {
        return Some("PID 2 (kthreadd kernel thread) is protected and cannot be signaled".into());
    }
    if let Some(tgid) = read_proc_tgid(pid)
        && tgid != pid
    {
        return Some(format!(
            "PID {pid} is a thread (TID of TGID {tgid}); only process leaders can be signaled"
        ));
    }
    if let Some(target) = read_proc_identity(pid) {
        if target.ppid == 2 {
            return Some(format!(
                "PID {pid} ({}) is a kernel thread and cannot be signaled",
                sanitize(&target.name)
            ));
        }
        let comm = target.name.to_ascii_lowercase();
        if PROTECTED_DAEMON_COMMS.contains(&comm.as_str()) {
            return Some(format!(
                "PID {pid} ({}) is a protected critical system daemon and cannot be signaled",
                sanitize(&target.name)
            ));
        }
    }
    let me = std::process::id();
    if pid == me {
        return Some(format!("PID {pid} (rusty-commander itself) is protected"));
    }
    // Walk our own ancestor chain up to PID 1.
    let mut cur = me;
    for _ in 0..64 {
        let Some(entry) = read_proc_identity(cur) else {
            break;
        };
        if entry.ppid == pid {
            return Some(format!(
                "PID {pid} is an ancestor of rusty-commander and is protected"
            ));
        }
        if entry.ppid <= 1 || entry.ppid == cur {
            break;
        }
        cur = entry.ppid;
    }
    None
}

