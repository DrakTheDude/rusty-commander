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
}

impl AuditLog {
    pub fn open(path: Option<PathBuf>) -> Self {
        Self { path }
    }

    pub fn disabled() -> Self {
        Self { path: None }
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Emit one structured JSONL event. Never returns an error or panics.
    pub fn emit(&self, level: Level, event: &str, fields: Value) {
        let Some(path) = &self.path else {
            return;
        };
        let line = format_event(level, event, fields);
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let mut opts = OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        if let Ok(mut f) = opts.open(path) {
            let _ = writeln!(f, "{line}");
        }
    }
}

pub fn default_path() -> PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .map(|h| h.join(".local").join("state"))
                .unwrap_or_else(std::env::temp_dir)
        });
    base.join("rusty-commander").join("agent.jsonl")
}

fn is_secret_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    // Note: `gate_id` / `approval_id` / `tool_call_id` are identifiers, not secrets.
    SECRET_KEYS.iter().any(|k| lower.contains(k))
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

        // Writing to an impossible path stays silent and never panics.
        let bad = AuditLog::open(Some(PathBuf::from("/dev/null/cannot-create/agent.jsonl")));
        bad.emit(Level::Info, "noop", json!({}));
    }
}
