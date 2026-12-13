//! Command-line history: Ctrl+E goes back, Ctrl+X forward (Norton Commander's keys), Alt+F8
//! shows the list. Saved to `$XDG_STATE_HOME/rusty-commander/history` (default
//! `~/.local/state/…`), one command per line.
//!
//! As in bash with `HISTCONTROL=ignorespace`, a command typed with a leading space is run but
//! not remembered: the way to keep a password out of the file.

use std::fs;
use std::io::Write;
use std::path::PathBuf;

const KEEP: usize = 500;

pub struct History {
    pub entries: Vec<String>,
    /// Where Ctrl+E/Ctrl+X are in `entries`; None = not browsing.
    pos: Option<usize>,
    /// What was typed before browsing started, given back when Ctrl+X runs past the end.
    draft: String,
    file: Option<PathBuf>,
}

pub fn default_path() -> PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| "/".into())
                .join(".local/state")
        });
    base.join("rusty-commander").join("history")
}

impl History {
    /// Read the file if there is one. A missing or unreadable file is an empty history, never
    /// an error: history is a convenience.
    pub fn load(file: Option<PathBuf>) -> Self {
        let entries = file
            .as_ref()
            .and_then(|f| fs::read_to_string(f).ok())
            .map(|t| t.lines().map(str::to_string).collect::<Vec<_>>())
            .unwrap_or_default();
        let skip = entries.len().saturating_sub(KEEP);
        Self {
            entries: entries[skip..].to_vec(),
            pos: None,
            draft: String::new(),
            file,
        }
    }

    /// Remember a command that was run. Leading space: not remembered. The same command twice
    /// in a row: once.
    pub fn push(&mut self, cmd: &str) {
        self.pos = None;
        if cmd.starts_with(' ') || cmd.trim().is_empty() {
            return;
        }
        let cmd = cmd.trim_end().to_string();
        if self.entries.last() == Some(&cmd) {
            return;
        }
        self.entries.push(cmd.clone());
        let trimmed = self.entries.len() > KEEP;
        if trimmed {
            self.entries.remove(0);
        }
        self.save(&cmd, trimmed);
    }

    /// Append one line; rewrite the whole file only when the oldest entry fell off.
    /// Enforces `0700` dir and `0600` file permissions (`O_NOFOLLOW`) so command history stays private.
    fn save(&self, cmd: &str, rewrite: bool) {
        let Some(f) = &self.file else { return };
        if let Some(dir) = f.parent()
            && crate::audit::ensure_private_dir(dir, false).is_err()
        {
            return;
        }
        let _ = if rewrite {
            if let Some(dir) = f.parent()
                && let Ok((tmp, mut h)) = crate::audit::create_private_file(dir, ".history", ".tmp")
            {
                let res = h
                    .write_all((self.entries.join("\n") + "\n").as_bytes())
                    .and_then(|_| fs::rename(&tmp, f));
                if res.is_err() {
                    let _ = fs::remove_file(&tmp);
                }
                res
            } else {
                Ok(())
            }
        } else {
            let mut opts = fs::OpenOptions::new();
            opts.create(true).append(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
            }
            opts.open(f).and_then(|mut h| writeln!(h, "{cmd}"))
        };
    }

    /// Ctrl+E: the command before the one shown. `current` is the command line as typed.
    pub fn back(&mut self, current: &str) -> Option<String> {
        if self.entries.is_empty() {
            return None;
        }
        let at = match self.pos {
            None => {
                self.draft = current.to_string();
                self.entries.len() - 1
            }
            Some(0) => 0,
            Some(i) => i - 1,
        };
        self.pos = Some(at);
        Some(self.entries[at].clone())
    }

    /// Ctrl+X: the command after the one shown; past the newest, what was typed before.
    pub fn forward(&mut self) -> Option<String> {
        let at = self.pos?;
        if at + 1 < self.entries.len() {
            self.pos = Some(at + 1);
            Some(self.entries[at + 1].clone())
        } else {
            self.pos = None;
            Some(std::mem::take(&mut self.draft))
        }
    }

    /// Typing or Esc ends browsing.
    pub fn stop_browsing(&mut self) {
        self.pos = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn back_and_forward_walk_and_return_the_draft() {
        let mut h = History::load(None);
        for c in ["ls", "make", "git status"] {
            h.push(c);
        }
        assert_eq!(h.back("half typed").as_deref(), Some("git status"));
        assert_eq!(h.back("").as_deref(), Some("make"));
        assert_eq!(h.back("").as_deref(), Some("ls"));
        assert_eq!(h.back("").as_deref(), Some("ls"), "stops at the oldest");
        assert_eq!(h.forward().as_deref(), Some("make"));
        assert_eq!(h.forward().as_deref(), Some("git status"));
        assert_eq!(
            h.forward().as_deref(),
            Some("half typed"),
            "the draft comes back"
        );
        assert_eq!(h.forward(), None);
    }

    #[test]
    fn leading_space_and_repeats_are_not_kept() {
        let mut h = History::load(None);
        h.push("ls");
        h.push("ls");
        h.push(" export TOKEN=secret");
        assert_eq!(h.entries, ["ls"]);
    }

    #[test]
    fn saved_across_runs_and_capped() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("state/history");
        let mut h = History::load(Some(f.clone()));
        h.push("one");
        h.push("two");
        assert_eq!(History::load(Some(f.clone())).entries, ["one", "two"]);
        for i in 0..KEEP + 5 {
            h.push(&format!("c{i}"));
        }
        let again = History::load(Some(f));
        assert_eq!(again.entries.len(), KEEP);
        assert_eq!(again.entries.last().unwrap(), &format!("c{}", KEEP + 4));
    }
}
