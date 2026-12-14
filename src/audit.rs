//! Append-only JSONL audit log with secret redaction.
//!
//! Writes one structured JSON object per line to
//! `$XDG_STATE_HOME/rusty-commander/agent.jsonl` (never inside config dirs).
//! Guarantees:
//! - Fixed envelope: `ts`, `level`, `event`, `version`.
//! - Redaction by key name (`pass|password|secret|token|key|authorization|cookie`).
//! - Value cap (2 KiB) and line cap (16 KiB) so one event can never blow up the log.
//! - Never panics or fails a caller if the filesystem sink is unwritable.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::Utc;
use serde_json::{Map, Value, json};

const MAX_VALUE_BYTES: usize = 2048;
const MAX_LINE_BYTES: usize = 16_384;
const MAX_DEPTH: usize = 6;

const SECRET_KEYS: [&str; 14] = [
    "pass",
    "password",
    "secret",
    "token",
    "api_key",
    "apikey",
    "private_key",
    "ssh_key",
    "access_key",
    "signing_key",
    "credential",
    "bearer",
    "authorization",
    "cookie",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Info,
    Warn,
    Alert,
}

impl Level {
    fn as_str(self) -> &'static str {
        match self {
            Level::Info => "info",
            Level::Warn => "warn",
            Level::Alert => "alert",
        }
    }
}

#[derive(Clone, Debug)]
pub struct AuditLog {
    path: Option<PathBuf>,
    last_error: std::sync::Arc<std::sync::Mutex<Option<String>>>,
}

impl AuditLog {
    pub fn open(path: Option<PathBuf>) -> Self {
        Self {
            path,
            last_error: std::sync::Arc::new(std::sync::Mutex::new(None)),
        }
    }

    pub fn disabled() -> Self {
        Self {
            path: None,
            last_error: std::sync::Arc::new(std::sync::Mutex::new(None)),
        }
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Returns the most recent audit sink I/O error, if any write failed.
    pub fn last_error(&self) -> Option<String> {
        self.last_error.lock().ok().and_then(|g| g.clone())
    }

    fn record_error(&self, msg: String) {
        if let Ok(mut g) = self.last_error.lock() {
            *g = Some(msg);
        }
    }

    /// Emit one structured JSONL event. Never panics; records sink I/O failures in `last_error`.
    pub fn emit(&self, level: Level, event: &str, fields: Value) {
        let Some(path) = &self.path else {
            return;
        };
        let line = format_event(level, event, fields);
        if let Some(parent) = path.parent()
            && let Err(e) = ensure_private_dir(parent, false)
        {
            self.record_error(format!("audit dir {}: {e}", parent.display()));
            return;
        }
        let mut opts = OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        match opts.open(path) {
            Ok(mut f) => {
                if let Err(e) = writeln!(f, "{line}") {
                    self.record_error(format!("audit write {}: {e}", path.display()));
                }
            }
            Err(e) => {
                self.record_error(format!("audit open {}: {e}", path.display()));
            }
        }
    }
}

/// Ensure `dir` exists as a real (non-symlink) directory owned by the current effective UID with
/// mode `0700`.
/// - When `strict_existing` is `true` (e.g. under shared `/tmp`), any pre-existing directory with
///   group/other bits (`mode & 0o077 != 0`) is refused immediately.
/// - When `strict_existing` is `false` (e.g. `~/.local/state/rusty-commander`), an existing
///   user-owned non-symlink directory with looser legacy permissions is tightened to `0700`.
pub fn ensure_private_dir(dir: &Path, strict_existing: bool) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
        if let Some(parent) = dir.parent()
            && !parent.as_os_str().is_empty()
            && !parent.exists()
        {
            fs::create_dir_all(parent)?;
        }
        match fs::DirBuilder::new().mode(0o700).create(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        let meta = fs::symlink_metadata(dir)?;
        if !meta.file_type().is_dir() || meta.file_type().is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("{} is not a real directory", dir.display()),
            ));
        }
        // SAFETY: geteuid has no preconditions and cannot fail.
        let euid = unsafe { libc::geteuid() };
        if meta.uid() != euid {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("{} is owned by uid {}, expected {euid}", dir.display(), meta.uid()),
            ));
        }
        if (meta.mode() & 0o077) != 0 {
            if strict_existing {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!(
                        "{} has unsafe permissions {:o} (expected 0700)",
                        dir.display(),
                        meta.mode() & 0o777
                    ),
                ));
            }
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
            let after = fs::symlink_metadata(dir)?;
            if after.file_type().is_symlink() || after.uid() != euid || (after.mode() & 0o077) != 0
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!("could not enforce 0700 on {}", dir.display()),
                ));
            }
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = strict_existing;
        fs::create_dir_all(dir)
    }
}

/// Return a verified `0700` per-user runtime directory (`$XDG_RUNTIME_DIR/rusty-commander-<uid>`,
/// or `<temp_dir>/rusty-commander-<uid>` only if owned by the current EUID with mode `0700`).
pub fn secure_runtime_dir() -> std::io::Result<PathBuf> {
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(std::env::temp_dir);
    #[cfg(unix)]
    let uid = unsafe { libc::geteuid() };
    #[cfg(not(unix))]
    let uid = 0u32;
    let dir = base.join(format!("rusty-commander-{uid}"));
    ensure_private_dir(&dir, true)?;
    Ok(dir)
}

/// Create a new private file (`0600`, `O_CREAT|O_EXCL|O_NOFOLLOW`) inside `dir` using a unique
/// random-ish name so pre-planted symlinks or files in shared dirs can never be followed/clobbered.
pub fn create_private_file(dir: &Path, prefix: &str, suffix: &str) -> std::io::Result<(PathBuf, fs::File)> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    ensure_private_dir(dir, true)?;
    let pid = std::process::id();
    for attempt in 0..32u64 {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let name = format!("{prefix}-{pid}-{nanos:x}-{seq:x}-{attempt}{suffix}");
        let path = dir.join(name);
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        match opts.open(&path) {
            Ok(f) => return Ok((path, f)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not allocate unique private temp file",
    ))
}

pub fn default_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .map(|h| h.join(".local").join("state"))
        })?;
    Some(base.join("rusty-commander").join("agent.jsonl"))
}

/// Split an identifier into lowercase words on `_`, `-`, `.`, and camelCase / PascalCase boundaries
/// (e.g. `accessToken` -> `["access", "token"]`, `x-api-key` -> `["x", "api", "key"]`).
fn split_key_segments(key: &str) -> Vec<String> {
    let mut segs = Vec::new();
    let mut cur = String::new();
    let chars: Vec<char> = key.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        if matches!(c, '_' | '-' | '.') || !c.is_alphanumeric() {
            if !cur.is_empty() {
                segs.push(std::mem::take(&mut cur));
            }
            continue;
        }
        let prev_lower = i > 0 && chars[i - 1].is_lowercase();
        let next_lower = i + 1 < chars.len() && chars[i + 1].is_lowercase();
        let prev_upper = i > 0 && chars[i - 1].is_uppercase();
        if c.is_uppercase() && !cur.is_empty() && (prev_lower || (prev_upper && next_lower)) {
            segs.push(std::mem::take(&mut cur));
        }
        cur.push(c.to_ascii_lowercase());
    }
    if !cur.is_empty() {
        segs.push(cur);
    }
    segs
}

fn is_secret_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    // Exact full-name match or word-segment match so `"passed"` is NOT matched by `"pass"`.
    if SECRET_KEYS.iter().any(|&k| lower == k) {
        return true;
    }
    let segs = split_key_segments(key);
    if segs.iter().any(|seg| {
        matches!(
            seg.as_str(),
            "pass"
                | "passwd"
                | "password"
                | "secret"
                | "token"
                | "apikey"
                | "credential"
                | "credentials"
                | "bearer"
                | "authorization"
                | "cookie"
        )
    }) {
        return true;
    }
    // Redact compound `key` fields (e.g. `x-api-key`, `privateKey`, `aws_access_key_id`, `ssh_key`)
    // without redacting benign fields like `key` or `primary_key`.
    let has_key = segs.iter().any(|s| s == "key" || s == "keys");
    has_key
        && segs.iter().any(|s| {
            matches!(
                s.as_str(),
                "api" | "access" | "private" | "signing" | "ssh" | "auth" | "master" | "encryption"
            )
        })
}

fn sanitize_value(v: Value, depth: usize) -> Value {
    if depth >= MAX_DEPTH {
        return Value::String("[MAX_DEPTH]".into());
    }
    match v {
        Value::String(s) => {
            if s.len() > MAX_VALUE_BYTES {
                let mut end = MAX_VALUE_BYTES;
                while end > 0 && !s.is_char_boundary(end) {
                    end -= 1;
                }
                let cut = &s[..end];
                Value::String(format!("{cut}…[truncated {} bytes]", s.len()))
            } else {
                Value::String(s)
            }
        }
        Value::Array(arr) => {
            let capped: Vec<Value> = arr
                .into_iter()
                .take(64)
                .map(|x| sanitize_value(x, depth + 1))
                .collect();
            Value::Array(capped)
        }
        Value::Object(map) => {
            let mut out = Map::new();
            for (k, val) in map.into_iter().take(64) {
                let clean = if is_secret_key(&k) {
                    Value::String("[REDACTED]".into())
                } else {
                    sanitize_value(val, depth + 1)
                };
                out.insert(k, clean);
            }
            Value::Object(out)
        }
        other => other,
    }
}

fn format_event(level: Level, event: &str, fields: Value) -> String {
    let mut env = Map::new();
    env.insert("ts".into(), Value::String(Utc::now().to_rfc3339()));
    env.insert("level".into(), Value::String(level.as_str().into()));
    env.insert("event".into(), Value::String(event.into()));
    env.insert(
        "version".into(),
        Value::String(env!("CARGO_PKG_VERSION").into()),
    );
    if let Value::Object(map) = sanitize_value(fields, 0) {
        for (k, v) in map {
            if !matches!(k.as_str(), "ts" | "level" | "event" | "version") {
                env.insert(k, v);
            }
        }
    }
    let s = serde_json::to_string(&Value::Object(env)).unwrap_or_else(|_| {
        json!({
            "ts": Utc::now().to_rfc3339(),
            "level": "alert",
            "event": "audit.serialize_error",
            "version": env!("CARGO_PKG_VERSION"),
        })
        .to_string()
    });
    if s.len() > MAX_LINE_BYTES {
        json!({
            "ts": Utc::now().to_rfc3339(),
            "level": level.as_str(),
            "event": event,
            "version": env!("CARGO_PKG_VERSION"),
            "truncated_line_bytes": s.len(),
        })
        .to_string()
    } else {
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emits_jsonl_with_envelope_and_redacts_secret_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.jsonl");
        let log = AuditLog::open(Some(path.clone()));
        log.emit(
            Level::Info,
            "tool.gate_approved",
            json!({
                "tool": "write_text_file",
                "approval_id": "gate-1",
                "api_key": "sk-super-secret",
                "nested": { "password": "hunter2", "target": "/tmp/a.txt" }
            }),
        );
        let text = fs::read_to_string(&path).unwrap();
        let v: Value = serde_json::from_str(text.trim()).unwrap();
        assert_eq!(v["event"], "tool.gate_approved");
        assert_eq!(v["level"], "info");
        assert!(v["ts"].as_str().is_some());
        assert_eq!(v["approval_id"], "gate-1");
        assert_eq!(v["api_key"], "[REDACTED]");
        assert_eq!(v["nested"]["password"], "[REDACTED]");
        assert_eq!(v["nested"]["target"], "/tmp/a.txt");
    }

    #[test]
    fn caps_oversized_values_and_never_panics_on_bad_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.jsonl");
        let log = AuditLog::open(Some(path.clone()));
        let huge = "x".repeat(50_000);
        log.emit(Level::Warn, "tool.executed", json!({ "output": huge }));
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.len() <= MAX_LINE_BYTES + 2);
        assert!(text.contains("truncated"));

        // Writing to an impossible path records an error without panicking.
        let bad = AuditLog::open(Some(PathBuf::from("/dev/null/cannot-create/agent.jsonl")));
        bad.emit(Level::Info, "noop", json!({}));
        assert!(bad.last_error().is_some());
    }

    #[test]
    fn redaction_preserves_passed_field_and_private_dir_rejects_symlinks_and_loose_modes() {
        use std::os::unix::fs::PermissionsExt;
        assert!(!is_secret_key("passed"), "`passed` must not be redacted");
        assert!(!is_secret_key("approval_id"));
        assert!(!is_secret_key("primary_key"));
        assert!(is_secret_key("password"));
        assert!(is_secret_key("db_pass"));
        assert!(is_secret_key("api_key"));
        assert!(is_secret_key("bearer_token"));
        assert!(is_secret_key("accessToken"));
        assert!(is_secret_key("clientSecret"));
        assert!(is_secret_key("privateKey"));
        assert!(is_secret_key("x-api-key"));
        assert!(is_secret_key("aws_access_key_id"));

        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        fs::create_dir(&real).unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            ensure_private_dir(&real, true).is_err(),
            "strict mode must refuse 0755 dir"
        );
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(
            ensure_private_dir(&link, true).is_err(),
            "must refuse symlinked runtime dir"
        );
        assert!(
            ensure_private_dir(&link, false).is_err(),
            "non-strict mode must still refuse symlinks"
        );
    }
}
