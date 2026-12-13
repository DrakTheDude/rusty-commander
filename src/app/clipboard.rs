//! Command-line cursor editing, bracketed paste sanitization, OSC 52, and host clipboard I/O.

use std::time::Duration;

use super::{App, Popup};

/// Pure-Rust RFC 4648 base64 encoder (used for OSC 52 terminal clipboard copy).
pub fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Build an OSC 52 clipboard sequence (`\x1b]52;c;<base64>\x07`) understood by Windows Terminal,
/// Ghostty, WezTerm, Kitty, Alacritty, iTerm2, and SSH sessions.
pub fn osc52_sequence(text: &str) -> String {
    // Cap at 64 KiB so a huge reply never exceeds terminal OSC buffer limits.
    let bytes = text.as_bytes();
    let slice = if bytes.len() > 65_536 {
        let mut end = 65_536;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        &bytes[..end]
    } else {
        bytes
    };
    format!("\x1b]52;c;{}\x07", encode_base64(slice))
}

/// Sanitize pasted text for single-line inputs (command line, Agent prompt, Transfer, Settings).
/// Collapses CR/LF/Tab into single spaces, drops control chars, and caps length to 16 KiB.
pub fn sanitize_paste(raw: &str) -> String {
    const MAX_PASTE_BYTES: usize = 16 * 1024;
    let trimmed = raw.trim_end_matches(['\r', '\n']);
    let mut out = String::with_capacity(trimmed.len().min(MAX_PASTE_BYTES));
    let mut prev_space = false;
    for ch in trimmed.chars() {
        let mapped = if matches!(ch, '\r' | '\n' | '\t') {
            if prev_space {
                continue;
            }
            prev_space = true;
            ' '
        } else if ch.is_control() {
            continue;
        } else {
            prev_space = false;
            ch
        };
        if out.len() + mapped.len_utf8() > MAX_PASTE_BYTES {
            break;
        }
        out.push(mapped);
    }
    out
}

/// Best-effort read of the host system clipboard (Wayland, X11, or WSL Windows clipboard).
pub fn read_system_clipboard() -> Option<String> {
    if cfg!(test) {
        return None;
    }
    use std::process::Command;
    let timeout = Duration::from_millis(1500);
    let mut candidates: Vec<(&str, &[&str])> = Vec::new();
    #[cfg(target_os = "macos")]
    if crate::caps::in_path("pbpaste") {
        candidates.push(("pbpaste", &[]));
    }
    if std::env::var_os("WAYLAND_DISPLAY").is_some() && crate::caps::in_path("wl-paste") {
        candidates.push(("wl-paste", &["--no-newline"]));
    }
    if std::env::var_os("DISPLAY").is_some() {
        if crate::caps::in_path("xclip") {
            candidates.push(("xclip", &["-o", "-selection", "clipboard"]));
        }
        if crate::caps::in_path("xsel") {
            candidates.push(("xsel", &["--clipboard", "--output"]));
        }
    }
    if crate::net::is_wsl() && crate::caps::in_path("powershell.exe") {
        candidates.push((
            "powershell.exe",
            &["-NoProfile", "-NonInteractive", "-Command", "Get-Clipboard"],
        ));
    }
    for (bin, args) in candidates {
        if let Ok(out) = crate::caps::output_within(Command::new(bin).args(args), timeout)
            && out.status.success()
        {
            let text = String::from_utf8_lossy(&out.stdout).into_owned();
            if !text.is_empty() {
                return Some(text);
            }
        }
    }
    None
}

/// Best-effort write to the host system clipboard (runs in a background thread alongside OSC 52).
pub fn write_system_clipboard(text: String) {
    if cfg!(test) || text.is_empty() {
        return;
    }
    std::thread::spawn(move || {
        use std::io::Write;
        use std::process::{Command, Stdio};
        let target: Option<(&str, &[&str])> = if cfg!(target_os = "macos")
            && crate::caps::in_path("pbcopy")
        {
            Some(("pbcopy", &[]))
        } else if std::env::var_os("WAYLAND_DISPLAY").is_some() && crate::caps::in_path("wl-copy") {
                Some(("wl-copy", &[]))
            } else if std::env::var_os("DISPLAY").is_some() && crate::caps::in_path("xclip") {
                Some(("xclip", &["-selection", "clipboard"]))
            } else if std::env::var_os("DISPLAY").is_some() && crate::caps::in_path("xsel") {
                Some(("xsel", &["--clipboard", "--input"]))
            } else if crate::net::is_wsl() && crate::caps::in_path("clip.exe") {
                Some(("clip.exe", &[]))
            } else {
                None
            };
        let Some((bin, args)) = target else {
            return;
        };
        if let Ok(mut child) = Command::new(bin)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(text.as_bytes());
            }
            let _ = child.wait();
        }
    });
}


impl App {

    /// Replace the command line text and place the cursor at the end.
    pub(crate) fn set_cmdline(&mut self, text: String) {
        self.cmdline_cursor = text.chars().count();
        self.cmdline = text;
    }

    /// Clear the command line and reset the cursor to 0.
    pub(crate) fn clear_cmdline(&mut self) {
        self.cmdline.clear();
        self.cmdline_cursor = 0;
    }

    pub(super) fn cmdline_byte_pos(&self) -> usize {
        let len = self.cmdline.chars().count();
        let idx = self.cmdline_cursor.min(len);
        self.cmdline
            .char_indices()
            .nth(idx)
            .map_or(self.cmdline.len(), |(b, _)| b)
    }

    pub(super) fn cmdline_insert_char(&mut self, c: char) {
        let byte = self.cmdline_byte_pos();
        self.cmdline.insert(byte, c);
        self.cmdline_cursor = self.cmdline_cursor.min(self.cmdline.chars().count()) + 1;
    }

    pub(super) fn cmdline_insert_str(&mut self, s: &str) {
        if s.is_empty() {
            return;
        }
        let byte = self.cmdline_byte_pos();
        self.cmdline.insert_str(byte, s);
        self.cmdline_cursor = self
            .cmdline_cursor
            .saturating_add(s.chars().count())
            .min(self.cmdline.chars().count());
    }

    pub(super) fn cmdline_backspace(&mut self) {
        let len = self.cmdline.chars().count();
        let cur = self.cmdline_cursor.min(len);
        if cur == 0 {
            return;
        }
        let prev_byte = self
            .cmdline
            .char_indices()
            .nth(cur - 1)
            .map_or(0, |(b, _)| b);
        self.cmdline.remove(prev_byte);
        self.cmdline_cursor = cur - 1;
    }

    pub(super) fn cmdline_delete(&mut self) {
        let len = self.cmdline.chars().count();
        let cur = self.cmdline_cursor.min(len);
        if cur >= len {
            return;
        }
        let byte = self.cmdline_byte_pos();
        self.cmdline.remove(byte);
        self.cmdline_cursor = cur;
    }

    pub(super) fn cmdline_move_left(&mut self) {
        let len = self.cmdline.chars().count();
        self.cmdline_cursor = self.cmdline_cursor.min(len).saturating_sub(1);
    }

    pub(super) fn cmdline_move_right(&mut self) {
        let len = self.cmdline.chars().count();
        self.cmdline_cursor = (self.cmdline_cursor.min(len) + 1).min(len);
    }

    pub(super) fn cmdline_move_word_left(&mut self) {
        let chars: Vec<char> = self.cmdline.chars().collect();
        let mut i = self.cmdline_cursor.min(chars.len());
        while i > 0 && chars[i - 1].is_whitespace() {
            i -= 1;
        }
        while i > 0 && !chars[i - 1].is_whitespace() {
            i -= 1;
        }
        self.cmdline_cursor = i;
    }

    pub(super) fn cmdline_move_word_right(&mut self) {
        let chars: Vec<char> = self.cmdline.chars().collect();
        let mut i = self.cmdline_cursor.min(chars.len());
        while i < chars.len() && !chars[i].is_whitespace() {
            i += 1;
        }
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        self.cmdline_cursor = i;
    }

    pub(super) fn cmdline_delete_prev_word(&mut self) {
        let chars: Vec<char> = self.cmdline.chars().collect();
        let end = self.cmdline_cursor.min(chars.len());
        if end == 0 {
            return;
        }
        let mut start = end;
        while start > 0 && chars[start - 1].is_whitespace() {
            start -= 1;
        }
        while start > 0 && !chars[start - 1].is_whitespace() {
            start -= 1;
        }
        let start_b = self.cmdline.char_indices().nth(start).map_or(0, |(b, _)| b);
        let end_b = self
            .cmdline
            .char_indices()
            .nth(end)
            .map_or(self.cmdline.len(), |(b, _)| b);
        self.cmdline.replace_range(start_b..end_b, "");
        self.cmdline_cursor = start;
    }

    pub(crate) fn copy_to_clipboard(&mut self, text: String, label: &str) {
        self.last_yanked = Some(text.clone());
        self.pending_clipboard = Some(text);
        self.verdict(format!("Copied {label} to clipboard"), false);
    }

    /// Paste text (from terminal bracketed paste or Ctrl+V) into whichever input field is active.
    pub fn handle_paste(&mut self, raw: &str) {
        let clean = sanitize_paste(raw);
        if clean.is_empty() {
            return;
        }
        self.message = None;
        self.armed = None;
        if let Some(Popup::Transfer(t)) = &mut self.popup {
            if t.conflicts.is_empty() {
                t.target.push_str(&clean);
                t.error = None;
            }
            return;
        }
        if let Some(Popup::Settings(st)) = &mut self.popup {
            if let Some(buf) = &mut st.editing {
                buf.push_str(&clean);
            }
            return;
        }
        if self.popup.is_some() {
            return;
        }
        if self.panels[self.active].searching {
            self.panels[self.active].filter.push_str(&clean);
            return;
        }
        self.history.stop_browsing();
        self.panels[self.active].provider.chat_prompt_reset();
        self.cmdline_insert_str(&clean);
    }

    /// Read from the host system clipboard (or in-app last yanked text) and paste at cursor.
    pub(crate) fn paste_from_clipboard(&mut self) {
        if let Some(text) = read_system_clipboard().or_else(|| self.last_yanked.clone()) {
            self.handle_paste(&text);
        } else {
            self.info("Clipboard is empty (or paste with terminal Ctrl+Shift+V)");
        }
    }
}
