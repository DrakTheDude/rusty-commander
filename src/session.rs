//! Workspace session persistence: `$XDG_STATE_HOME/rusty-commander/session.json`.
//!
//! Saves the left and right panel sources, their folders, optional selected item keys, the active
//! side, and the current layout (`Split`, `Detail`, or `Full`) on exit so reopening Rusty restores
//! the exact workspace when `restore_session` is enabled in Settings.
//!
//! Security invariants:
//! - Directory enforced to `0700` owned by the current EUID (`ensure_private_dir`).
//! - Writes go through a unique `0600` `O_CREAT|O_EXCL|O_NOFOLLOW` temp file + atomic rename.
//! - Reads open with `O_NOFOLLOW|O_NONBLOCK`, require a regular file owned by the current EUID,
//!   and cap input at 64 KiB. Missing or malformed files silently return `None`.

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::config::LayoutPref;
use crate::provider::Source;

const MAX_SESSION_BYTES: u64 = 64 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PanelSnapshot {
    pub source: String,
    pub last_dir: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor_key: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceSession {
    pub left: PanelSnapshot,
    pub right: PanelSnapshot,
    pub active: usize,
    pub layout: LayoutPref,
}

pub fn default_path() -> PathBuf {
    crate::history::default_path().with_file_name("session.json")
}

pub fn source_to_key(src: Source) -> &'static str {
    match src {
        Source::Dashboard => "dashboard",
        Source::Files => "files",
        Source::Jobs => "jobs",
        Source::Network => "network",
        Source::Apps => "apps",
        Source::Services => "services",
        Source::Containers => "containers",
        Source::Kubernetes => "kubernetes",
        Source::Processes => "processes",
        Source::Performance => "performance",
        Source::Agent => "agent",
        Source::Find => "search",
    }
}

pub fn source_from_key(raw: &str) -> Option<Source> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "dashboard" | "dash" => Some(Source::Dashboard),
        "files" => Some(Source::Files),
        "jobs" => Some(Source::Jobs),
        "network" => Some(Source::Network),
        "apps" | "applications" => Some(Source::Apps),
        "services" => Some(Source::Services),
        "containers" => Some(Source::Containers),
        "kubernetes" | "k8s" => Some(Source::Kubernetes),
        "processes" => Some(Source::Processes),
        "performance" | "perf" => Some(Source::Performance),
        "agent" => Some(Source::Agent),
        "search" | "find" => Some(Source::Find),
        _ => None,
    }
}

pub fn save(path: &Path, session: &WorkspaceSession) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    crate::audit::ensure_private_dir(parent, false)
        .with_context(|| format!("could not secure {}", parent.display()))?;
    let json = serde_json::to_string_pretty(session)?;
    let (tmp_path, mut tmp_file) = crate::audit::create_private_file(parent, ".session", ".tmp")
        .with_context(|| format!("could not create temp session in {}", parent.display()))?;
    if let Err(e) = tmp_file
        .write_all(json.as_bytes())
        .and_then(|()| tmp_file.write_all(b"\n"))
        .and_then(|()| tmp_file.flush())
    {
        drop(tmp_file);
        let _ = fs::remove_file(&tmp_path);
        return Err(e).with_context(|| format!("could not write {}", tmp_path.display()));
    }
    drop(tmp_file);
    if let Err(e) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(e).with_context(|| format!("could not save {}", path.display()));
    }
    Ok(())
}

pub fn load(path: &Path) -> Option<WorkspaceSession> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = opts.open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid has no preconditions and cannot fail.
        let euid = unsafe { libc::geteuid() };
        if meta.uid() != euid {
            return None;
        }
    }
    let mut buf = Vec::new();
    file.take(MAX_SESSION_BYTES + 1)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() as u64 > MAX_SESSION_BYTES {
        return None;
    }
    serde_json::from_slice(&buf).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn all_sources_round_trip() {
        for src in Source::ALL {
            let key = source_to_key(src);
            assert_eq!(source_from_key(key), Some(src), "failed for {src:?}");
        }
        assert_eq!(source_from_key("unknown"), None);
    }

    #[test]
    fn save_and_load_round_trip_private_mode() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("state").join("session.json");
        let expected = WorkspaceSession {
            left: PanelSnapshot {
                source: "files".into(),
                last_dir: PathBuf::from("/tmp"),
                cursor_key: Some("notes.txt".into()),
            },
            right: PanelSnapshot {
                source: "agent".into(),
                last_dir: PathBuf::from("/var"),
                cursor_key: None,
            },
            active: 1,
            layout: LayoutPref::Detail,
        };
        save(&path, &expected).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::symlink_metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let loaded = load(&path).expect("session should load");
        assert_eq!(loaded, expected);
    }

    #[test]
    fn load_rejects_corrupt_and_oversized_files() {
        let dir = tempdir().unwrap();
        let bad = dir.path().join("bad.json");
        fs::write(&bad, b"{not json").unwrap();
        assert_eq!(load(&bad), None);

        let big = dir.path().join("big.json");
        fs::write(&big, vec![b' '; (MAX_SESSION_BYTES + 16) as usize]).unwrap();
        assert_eq!(load(&big), None);
    }

    #[cfg(unix)]
    #[test]
    fn load_refuses_symlink() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("real.json");
        let link = dir.path().join("session.json");
        let s = WorkspaceSession {
            left: PanelSnapshot {
                source: "files".into(),
                last_dir: PathBuf::from("/tmp"),
                cursor_key: None,
            },
            right: PanelSnapshot {
                source: "files".into(),
                last_dir: PathBuf::from("/tmp"),
                cursor_key: None,
            },
            active: 0,
            layout: LayoutPref::Split,
        };
        save(&target, &s).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert_eq!(load(&link), None);
    }
}
