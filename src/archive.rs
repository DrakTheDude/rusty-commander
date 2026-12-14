//! Read-only archive browsing and safe extraction for `FilesProvider`.
//!
//! Zero extra crate dependencies: uses standard Linux tools (`tar`, `unzip`, `dpkg-deb`)
//! behind bounded `output_within` timeouts with strict path-traversal (Zip-Slip) rejection.
//! Supports `.tar`, `.tar.gz`/`.tgz`, `.tar.bz2`/`.tbz2`, `.tar.xz`/`.txz`, `.tar.zst`/`.tzst`,
//! `.zip`, and `.deb`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::caps::output_within;
use crate::provider::sanitize;

const ARCHIVE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_PREVIEW_BYTES: usize = 512 * 1024;
const MAX_ARCHIVE_ENTRIES: usize = 10_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArchiveKind {
    Tar,
    Zip,
    Deb,
}

impl ArchiveKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Tar => "tar",
            Self::Zip => "zip",
            Self::Deb => "deb",
        }
    }
}

/// Detect whether `path` is a browsable archive by filename extension.
pub fn detect_archive(path: &Path) -> Option<ArchiveKind> {
    let name = path.file_name()?.to_string_lossy().to_ascii_lowercase();
    if name.ends_with(".tar")
        || name.ends_with(".tar.gz")
        || name.ends_with(".tgz")
        || name.ends_with(".tar.bz2")
        || name.ends_with(".tbz2")
        || name.ends_with(".tar.xz")
        || name.ends_with(".txz")
        || name.ends_with(".tar.zst")
        || name.ends_with(".tzst")
    {
        Some(ArchiveKind::Tar)
    } else if name.ends_with(".zip") {
        Some(ArchiveKind::Zip)
    } else if name.ends_with(".deb") {
        Some(ArchiveKind::Deb)
    } else {
        None
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArchiveEntry {
    /// Clean relative path inside the archive (no leading `./` or `/`, no trailing `/`).
    pub path: String,
    /// Original raw member name as reported by the archive tool (needed for `tar -xOf`).
    pub raw_path: String,
    pub is_dir: bool,
    pub size: u64,
    pub mode_str: String,
    pub date: String,
    pub time: String,
}

/// Reject archive member names that could be parsed as CLI flags (`-d...`) or glob patterns
/// (`*`, `?`, `[`, `\`) by `bsdtar` / Info-ZIP `unzip` / BusyBox.
fn has_unsafe_member_chars(raw: &str) -> bool {
    let trimmed = raw.trim();
    trimmed.starts_with('-') || trimmed.contains(['*', '?', '[', '\\'])
}

/// Normalize an archive member path and reject `..`, null bytes, leading `-` flags, and glob chars.
pub fn clean_member_path(raw: &str) -> Option<(String, bool)> {
    if raw.contains('\0') || has_unsafe_member_chars(raw) {
        return None;
    }
    let is_dir_hint = raw.ends_with('/');
    let trimmed = raw
        .trim()
        .trim_start_matches("./")
        .trim_start_matches('/')
        .trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "." || trimmed.starts_with('-') {
        return None;
    }
    let mut parts = Vec::new();
    for comp in Path::new(trimmed).components() {
        match comp {
            Component::Normal(s) => parts.push(s.to_string_lossy().into_owned()),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some((parts.join("/"), is_dir_hint))
}

/// Convert `YYYY-MM-DD` (from `tar -tvf` / `dpkg-deb -c` / `unzip -l`) into `DD.MM.YY`
/// so it fits cleanly inside the 8-char `Date` column without truncation.
fn short_archive_date(raw: &str) -> String {
    let parts: Vec<&str> = raw.split('-').collect();
    if parts.len() == 3 && parts[0].len() == 4 && parts[1].len() == 2 && parts[2].len() == 2 {
        return format!("{}.{}.{}", parts[2], parts[1], &parts[0][2..]);
    }
    sanitize(raw)
}

/// Skip `count` whitespace-delimited tokens from `line`, returning `(tokens, rest_after_last)`.
fn split_leading_tokens(line: &str, count: usize) -> Option<(Vec<&str>, &str)> {
    let mut tokens = Vec::with_capacity(count);
    let mut idx = 0usize;
    let bytes = line.as_bytes();
    let len = bytes.len();
    for _ in 0..count {
        while idx < len && bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
        let start = idx;
        while idx < len && !bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
        if start == idx {
            return None;
        }
        tokens.push(&line[start..idx]);
    }
    Some((tokens, line[idx..].trim_start()))
}

/// Parse `tar -tvf` or `dpkg-deb -c` lines across both GNU tar and macOS BSD tar (`libarchive`):
/// - GNU: `drwxr-xr-x root/root         0 2026-12-12 19:00 ./usr/bin/`
/// - BSD: `-rw-r--r--  0 user   group    1234 Dec 13 10:15 path/to/file`
pub fn parse_tar_verbose(stdout: &str) -> Vec<ArchiveEntry> {
    let mut out = Vec::new();
    for line in stdout.lines().take(MAX_ARCHIVE_ENTRIES) {
        let Some((head, _)) = split_leading_tokens(line, 2) else {
            continue;
        };
        let mode_str = head[0];
        if mode_str.len() < 10 {
            continue;
        }
        // BSD tar (macOS libarchive) puts numeric link count in column 2 (`-rw-r--r-- 0 user group size Mon DD HH:MM name`).
        // GNU tar / dpkg-deb puts `owner/group` in column 2 (`-rw-r--r-- user/group size YYYY-MM-DD HH:MM name`).
        let (size_s, date, time, rest) = if head[1].bytes().all(|b| b.is_ascii_digit()) {
            let Some((t, rest)) = split_leading_tokens(line, 8) else {
                continue;
            };
            (t[4], format!("{} {}", t[5], t[6]), t[7].to_string(), rest)
        } else {
            let Some((t, rest)) = split_leading_tokens(line, 5) else {
                continue;
            };
            (t[2], short_archive_date(t[3]), t[4].to_string(), rest)
        };
        let rest = rest.trim();
        if rest.is_empty() {
            continue;
        }
        // Strip symlink target (`foo -> bar`) or hardlink (`foo link to bar`).
        let raw_name = rest
            .split(" -> ")
            .next()
            .unwrap_or(rest)
            .split(" link to ")
            .next()
            .unwrap_or(rest)
            .trim();
        let Some((clean, slash_dir)) = clean_member_path(raw_name) else {
            continue;
        };
        let is_dir = mode_str.starts_with('d') || slash_dir;
        let size = size_s.parse::<u64>().unwrap_or(0);
        out.push(ArchiveEntry {
            path: clean,
            raw_path: raw_name.to_string(),
            is_dir,
            size,
            mode_str: sanitize(mode_str),
            date: sanitize(&date),
            time: sanitize(&time),
        });
    }
    out
}

/// Parse `unzip -l -qq` lines:
/// `     1234  2026-12-12 19:00   src/main.rs`
pub fn parse_unzip_list(stdout: &str) -> Vec<ArchiveEntry> {
    let mut out = Vec::new();
    for line in stdout.lines().take(MAX_ARCHIVE_ENTRIES) {
        let trimmed = line.trim_start();
        let mut parts = trimmed.splitn(4, char::is_whitespace);
        let Some(size_s) = parts.next() else {
            continue;
        };
        let Ok(size) = size_s.parse::<u64>() else {
            continue;
        };
        let rest1 = parts.next().unwrap_or("").trim_start();
        // Split date, time, name robustly across multiple spaces.
        let tokens: Vec<&str> = trimmed.split_whitespace().collect();
        if tokens.len() < 4 {
            let _ = rest1;
            continue;
        }
        let date = tokens[1];
        let time = tokens[2];
        let Some(tpos) = trimmed.find(time) else {
            continue;
        };
        let raw_name = trimmed[tpos + time.len()..].trim();
        let Some((clean, slash_dir)) = clean_member_path(raw_name) else {
            continue;
        };
        out.push(ArchiveEntry {
            path: clean,
            raw_path: raw_name.to_string(),
            is_dir: slash_dir,
            size,
            mode_str: if slash_dir {
                "drwxr-xr-x".into()
            } else {
                "-rw-r--r--".into()
            },
            date: short_archive_date(date),
            time: sanitize(time),
        });
    }
    out
}

/// List all members of `archive`.
pub fn list_entries(archive: &Path, kind: ArchiveKind) -> Result<Vec<ArchiveEntry>> {
    let mut cmd = match kind {
        ArchiveKind::Tar => {
            let mut c = Command::new("tar");
            c.args(["-tvf"]).arg(archive);
            c
        }
        ArchiveKind::Zip => {
            let mut c = Command::new("unzip");
            c.args(["-l", "-qq"]).arg(archive);
            c
        }
        ArchiveKind::Deb => {
            let mut c = Command::new("dpkg-deb");
            c.args(["-c"]).arg(archive);
            c
        }
    };
    cmd.stdin(Stdio::null());
    let out = output_within(&mut cmd, ARCHIVE_TIMEOUT)
        .with_context(|| format!("inspect {} archive {}", kind.label(), archive.display()))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let first = stderr.lines().next().unwrap_or("archive read failed").trim();
        bail!("cannot open archive: {}", sanitize(first));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let entries = match kind {
        ArchiveKind::Tar | ArchiveKind::Deb => parse_tar_verbose(&stdout),
        ArchiveKind::Zip => parse_unzip_list(&stdout),
    };
    Ok(entries)
}

/// Immediate virtual child row inside `inner_dir` (e.g. `""` for archive root or `"usr/bin"`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VirtualChild {
    pub name: String,
    pub full_path: String,
    pub raw_path: String,
    pub is_dir: bool,
    pub size: u64,
    pub mode_str: String,
    pub date: String,
    pub time: String,
}

/// Compute the immediate directory entries of `inner_dir` from a flat archive member list,
/// synthesizing intermediate folders when an archive omits explicit directory records.
pub fn children_of(all: &[ArchiveEntry], inner_dir: &str) -> Vec<VirtualChild> {
    let prefix = if inner_dir.is_empty() {
        String::new()
    } else {
        format!("{inner_dir}/")
    };
    let mut map: BTreeMap<String, VirtualChild> = BTreeMap::new();
    for e in all {
        let Some(rel) = e.path.strip_prefix(&prefix) else {
            continue;
        };
        if rel.is_empty() {
            continue;
        }
        if let Some((first, _rest)) = rel.split_once('/') {
            let full = if prefix.is_empty() {
                first.to_string()
            } else {
                format!("{prefix}{first}")
            };
            let raw_dir = if e.raw_path.starts_with("./") {
                format!("./{full}")
            } else {
                full.clone()
            };
            map.entry(first.to_string()).or_insert_with(|| VirtualChild {
                name: first.to_string(),
                full_path: full,
                raw_path: raw_dir,
                is_dir: true,
                size: 0,
                mode_str: "drwxr-xr-x".into(),
                date: e.date.clone(),
                time: e.time.clone(),
            });
        } else {
            map.insert(
                rel.to_string(),
                VirtualChild {
                    name: rel.to_string(),
                    full_path: e.path.clone(),
                    raw_path: e.raw_path.clone(),
                    is_dir: e.is_dir,
                    size: e.size,
                    mode_str: e.mode_str.clone(),
                    date: e.date.clone(),
                    time: e.time.clone(),
                },
            );
        }
    }
    let mut out: Vec<VirtualChild> = map.into_values().collect();
    out.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    out
}

/// Stream a single file member's raw bytes from `archive` (used by both `F3 View` and
/// single-file `F5 Extract` so extracting a file never recreates nested parent paths).
fn read_member_bytes(
    archive: &Path,
    kind: ArchiveKind,
    raw_member: &str,
    clean: &str,
) -> Result<Vec<u8>> {
    let tar_read = |tar_path: &Path| -> Result<Vec<u8>> {
        let mut candidates = vec![raw_member.to_string()];
        let dot_clean = format!("./{clean}");
        if !candidates.contains(&dot_clean) {
            candidates.push(dot_clean);
        }
        if !candidates.iter().any(|c| c == clean) {
            candidates.push(clean.to_string());
        }
        let mut last_err = String::new();
        for cand in &candidates {
            let mut cmd = Command::new("tar");
            cmd.args(["-xOf"])
                .arg(tar_path)
                .arg("--")
                .arg(cand)
                .stdin(Stdio::null());
            let out = output_within(&mut cmd, ARCHIVE_TIMEOUT)?;
            if out.status.success() {
                return Ok(out.stdout);
            }
            let stderr = String::from_utf8_lossy(&out.stderr);
            last_err = stderr
                .lines()
                .next()
                .unwrap_or("tar read failed")
                .trim()
                .to_string();
            if !stderr.contains("Not found in archive") {
                break;
            }
        }
        bail!("archive read failed: {}", sanitize(&last_err));
    };

    match kind {
        ArchiveKind::Tar => tar_read(archive),
        ArchiveKind::Zip => {
            if has_unsafe_member_chars(raw_member) || has_unsafe_member_chars(clean) {
                bail!("refusing unsafe zip member name (flag/glob characters)");
            }
            let mut cmd = Command::new("unzip");
            cmd.args(["-p"]).arg(archive).arg(raw_member).stdin(Stdio::null());
            let out = output_within(&mut cmd, ARCHIVE_TIMEOUT)?;
            if !out.status.success() {
                let first = String::from_utf8_lossy(&out.stderr)
                    .lines()
                    .next()
                    .unwrap_or("unzip read failed")
                    .trim()
                    .to_string();
                bail!("unzip read failed: {}", sanitize(&first));
            }
            Ok(out.stdout)
        }
        ArchiveKind::Deb => {
            use std::io::Write;
            let mut deb = Command::new("dpkg-deb");
            deb.args(["--fsys-tarfile"]).arg(archive).stdin(Stdio::null());
            let deb_out = output_within(&mut deb, ARCHIVE_TIMEOUT)?;
            if !deb_out.status.success() {
                bail!("dpkg-deb --fsys-tarfile failed");
            }
            let rt_dir = crate::audit::secure_runtime_dir()?;
            let (tmp_tar, mut f) = crate::audit::create_private_file(&rt_dir, "deb-read", ".tar")?;
            f.write_all(&deb_out.stdout)?;
            drop(f);
            let res = tar_read(&tmp_tar);
            let _ = fs::remove_file(&tmp_tar);
            res
        }
    }
}

/// Read a single file member purely in memory (capped to `MAX_PREVIEW_BYTES`) with no `/tmp` file.
pub fn read_member_preview(
    archive: &Path,
    kind: ArchiveKind,
    raw_member: &str,
) -> Result<Vec<u8>> {
    let Some((clean, _)) = clean_member_path(raw_member) else {
        bail!("refusing unsafe archive member path");
    };
    let mut bytes = read_member_bytes(archive, kind, raw_member, &clean)?;
    if bytes.len() > MAX_PREVIEW_BYTES {
        bytes.truncate(MAX_PREVIEW_BYTES);
    }
    Ok(bytes)
}

/// Extract a single file member to a private `0600` preview file (`O_CREAT|O_EXCL|O_NOFOLLOW`)
/// inside a verified `0700` per-user runtime directory so `F3 View` can render it safely.
pub fn extract_member_to_temp(
    archive: &Path,
    kind: ArchiveKind,
    raw_member: &str,
    display_name: &str,
) -> Result<PathBuf> {
    use std::io::Write;
    let bytes = read_member_preview(archive, kind, raw_member)?;
    let safe_name: String = Path::new(display_name)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "preview.txt".into())
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let dir = crate::audit::secure_runtime_dir()?;
    let (out_path, mut f) =
        crate::audit::create_private_file(&dir, "preview", &format!("-{safe_name}"))?;
    f.write_all(&bytes)?;
    Ok(out_path)
}

fn tar_extract_dir(tar_path: &Path, raw_member: &str, clean: &str, dest_dir: &Path) -> Result<()> {
    // Strip ancestor path segments so extracting `usr/share/doc` puts `doc/` directly inside `dest_dir`.
    let clean_depth = clean.split('/').count().saturating_sub(1);
    let mut candidates: Vec<(String, usize)> = vec![(
        raw_member.to_string(),
        clean_depth + usize::from(raw_member.starts_with("./")),
    )];
    let dot_clean = format!("./{clean}");
    if !candidates.iter().any(|(c, _)| c == &dot_clean) {
        candidates.push((dot_clean, clean_depth + 1));
    }
    if !candidates.iter().any(|(c, _)| c == clean) {
        candidates.push((clean.to_string(), clean_depth));
    }
    let mut last_err = String::new();
    for (cand, strip) in &candidates {
        let mut cmd = Command::new("tar");
        cmd.args(["-xf"])
            .arg(tar_path)
            .arg("-C")
            .arg(dest_dir)
            .args(["-k", "--no-same-owner", "--no-same-permissions"]);
        if *strip > 0 {
            cmd.arg(format!("--strip-components={strip}"));
        }
        cmd.arg("--").arg(cand).stdin(Stdio::null());
        let out = output_within(&mut cmd, ARCHIVE_TIMEOUT)?;
        if out.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&out.stderr);
        last_err = stderr
            .lines()
            .next()
            .unwrap_or("tar extract failed")
            .trim()
            .to_string();
        // Never swallow real filesystem errors (like Permission denied) by retrying another prefix.
        if !stderr.contains("Not found in archive") {
            break;
        }
    }
    bail!("extract failed: {}", sanitize(&last_err));
}

/// Safely extract `raw_member` from `archive` into `dest_dir` (used by `F5 Extract` and Agent).
/// - Single files extract cleanly to `<dest_dir>/<filename>` via `O_CREAT|O_EXCL|O_NOFOLLOW`
///   (refuses symlinks, existing files, and protected target paths).
/// - Folders extract cleanly without clobbering existing files or preserving setuid/owner bits.
pub fn extract_member_to_dir(
    archive: &Path,
    kind: ArchiveKind,
    raw_member: &str,
    is_dir: bool,
    dest_dir: &Path,
) -> Result<String> {
    let Some((clean, _)) = clean_member_path(raw_member) else {
        bail!("refusing unsafe archive member path");
    };
    if !dest_dir.is_dir() {
        bail!("destination {} is not a directory", dest_dir.display());
    }
    if let Some(why) = crate::tools::policy::protected_path_reason(dest_dir) {
        bail!("refusing to extract into protected path: {why}");
    }
    let leaf = clean.rsplit('/').next().unwrap_or(&clean);
    let final_target = dest_dir.join(leaf);
    if let Some(why) = crate::tools::policy::protected_path_reason(&final_target) {
        bail!("refusing to extract to protected path: {why}");
    }
    if !is_dir {
        let bytes = read_member_bytes(archive, kind, raw_member, &clean)?;
        crate::tools::policy::write_file_safely(&final_target, &bytes, false)
            .with_context(|| format!("write {}", final_target.display()))?;
        return Ok(format!("Extracted {leaf} → {}", final_target.display()));
    }
    match kind {
        ArchiveKind::Tar => {
            tar_extract_dir(archive, raw_member, &clean, dest_dir)?;
        }
        ArchiveKind::Zip => {
            if has_unsafe_member_chars(raw_member) || has_unsafe_member_chars(&clean) {
                bail!("refusing unsafe zip member name (flag/glob characters)");
            }
            let mut cmd = Command::new("unzip");
            cmd.args(["-n", "-q"])
                .arg(archive)
                .arg(format!("{clean}/*"))
                .arg("-d")
                .arg(dest_dir)
                .stdin(Stdio::null());
            let out = output_within(&mut cmd, ARCHIVE_TIMEOUT)?;
            if !out.status.success() {
                bail!(
                    "unzip extract failed: {}",
                    sanitize(String::from_utf8_lossy(&out.stderr).lines().next().unwrap_or(""))
                );
            }
        }
        ArchiveKind::Deb => {
            use std::io::Write;
            let mut deb = Command::new("dpkg-deb");
            deb.args(["--fsys-tarfile"]).arg(archive).stdin(Stdio::null());
            let deb_out = output_within(&mut deb, ARCHIVE_TIMEOUT)?;
            if !deb_out.status.success() {
                bail!("dpkg-deb --fsys-tarfile failed");
            }
            let rt_dir = crate::audit::secure_runtime_dir()?;
            let (tmp_tar, mut f) = crate::audit::create_private_file(&rt_dir, "deb-ext", ".tar")?;
            f.write_all(&deb_out.stdout)?;
            drop(f);
            let res = tar_extract_dir(&tmp_tar, raw_member, &clean, dest_dir);
            let _ = fs::remove_file(&tmp_tar);
            res?;
        }
    }
    Ok(format!("Extracted {leaf}/ → {}", dest_dir.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_member_path_rejects_zip_slip_and_normalizes() {
        assert_eq!(
            clean_member_path("./usr/bin/rusty"),
            Some(("usr/bin/rusty".into(), false))
        );
        assert_eq!(clean_member_path("dir/sub/"), Some(("dir/sub".into(), true)));
        assert_eq!(clean_member_path("../../etc/passwd"), None);
        assert_eq!(clean_member_path("foo/../bar"), None);
        assert_eq!(clean_member_path("./"), None);
    }

    #[test]
    fn parses_tar_and_unzip_and_synthesizes_virtual_folders() {
        let tar_out = "\
-rw-r--r-- root/root       42 2026-12-12 10:00 src/main.rs
-rw-r--r-- root/root       10 2026-12-12 10:01 README.md
-rw-r--r-- root/root       99 2026-12-12 10:02 ../../evil
";
        let entries = parse_tar_verbose(tar_out);
        assert_eq!(entries.len(), 2, "zip-slip entry must be dropped");
        let root_children = children_of(&entries, "");
        assert_eq!(root_children.len(), 2);
        assert_eq!(root_children[0].name, "src");
        assert!(root_children[0].is_dir);
        assert_eq!(root_children[1].name, "README.md");
        assert!(!root_children[1].is_dir);

        let sub = children_of(&entries, "src");
        assert_eq!(sub.len(), 1);
        assert_eq!(sub[0].name, "main.rs");
        assert_eq!(sub[0].size, 42);

        let zip_out = "     128  2026-12-12 10:00   docs/guide.md\n";
        let z = parse_unzip_list(zip_out);
        assert_eq!(z.len(), 1);
        assert_eq!(z[0].path, "docs/guide.md");
        assert_eq!(z[0].size, 128);
    }

    #[test]
    fn real_tar_gz_lists_previews_and_extracts() {
        let dir = tempfile::tempdir().unwrap();
        let src_dir = dir.path().join("srcpkg");
        fs::create_dir_all(src_dir.join("sub")).unwrap();
        fs::write(src_dir.join("sub/hello.txt"), "inside archive!\n").unwrap();
        let archive = dir.path().join("demo.tar.gz");
        let st = Command::new("tar")
            .args(["-czf"])
            .arg(&archive)
            .arg("-C")
            .arg(&src_dir)
            .arg("sub")
            .status()
            .unwrap();
        assert!(st.success());

        assert_eq!(detect_archive(&archive), Some(ArchiveKind::Tar));
        let entries = list_entries(&archive, ArchiveKind::Tar).unwrap();
        let sub_children = children_of(&entries, "sub");
        assert_eq!(sub_children.len(), 1);
        assert_eq!(sub_children[0].name, "hello.txt");

        let preview = extract_member_to_temp(
            &archive,
            ArchiveKind::Tar,
            &sub_children[0].raw_path,
            "hello.txt",
        )
        .unwrap();
        assert_eq!(fs::read_to_string(&preview).unwrap(), "inside archive!\n");

        let out_dir = dir.path().join("out");
        fs::create_dir_all(&out_dir).unwrap();
        let msg = extract_member_to_dir(
            &archive,
            ArchiveKind::Tar,
            &sub_children[0].raw_path,
            sub_children[0].is_dir,
            &out_dir,
        )
        .unwrap();
        assert!(msg.contains("Extracted"));
        assert_eq!(
            fs::read_to_string(out_dir.join("hello.txt")).unwrap(),
            "inside archive!\n"
        );

        // Re-extracting over an existing file must fail cleanly (no silent overwrite).
        assert!(
            extract_member_to_dir(
                &archive,
                ArchiveKind::Tar,
                &sub_children[0].raw_path,
                sub_children[0].is_dir,
                &out_dir,
            )
            .is_err(),
            "must refuse overwriting existing file"
        );

        // Extracting over a pre-planted symlink must fail and leave target untouched.
        let out_sym = dir.path().join("out_sym");
        fs::create_dir_all(&out_sym).unwrap();
        let victim = dir.path().join("victim.txt");
        fs::write(&victim, "untouched\n").unwrap();
        std::os::unix::fs::symlink(&victim, out_sym.join("hello.txt")).unwrap();
        assert!(
            extract_member_to_dir(
                &archive,
                ArchiveKind::Tar,
                &sub_children[0].raw_path,
                sub_children[0].is_dir,
                &out_sym,
            )
            .is_err(),
            "must refuse writing through symlink"
        );
        assert_eq!(fs::read_to_string(&victim).unwrap(), "untouched\n");
    }

    #[test]
    fn parses_bsd_tar_verbose_output() {
        let sample = "\
drwxr-xr-x  0 runner staff       0 Dec 13 10:15 sub/
-rw-r--r--  0 runner staff      12 Dec 13 10:15 sub/hello world.txt
lrwxr-xr-x  0 runner staff       0 Dec 13  2025 sub/link -> hello world.txt
";
        let entries = parse_tar_verbose(sample);
        assert_eq!(entries.len(), 3);
        assert!(entries[0].is_dir);
        assert_eq!(entries[0].path, "sub");
        assert_eq!(entries[1].path, "sub/hello world.txt");
        assert_eq!(entries[1].size, 12);
        assert_eq!(entries[2].path, "sub/link");
    }

    #[test]
    fn rejects_flag_injection_and_glob_archive_member_names() {
        assert!(clean_member_path("-dzzz").is_none());
        assert!(clean_member_path("./-dzzz").is_none());
        assert!(clean_member_path("a*").is_none());
        assert!(clean_member_path("dir/file?.txt").is_none());
        assert!(clean_member_path("c[12]").is_none());
        assert!(clean_member_path(r"a\b").is_none());
        assert_eq!(
            clean_member_path("sub/hello world.txt"),
            Some(("sub/hello world.txt".into(), false))
        );
    }
}
