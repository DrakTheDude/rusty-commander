//! Norton Commander style read-only `F3 View` file viewer.
//!
//! Pure Rust, zero external crates, safe on arbitrarily large files (reads at most 256 KiB):
//! - Code & config files: line-numbered IDE syntax highlighting (`crate::highlight`) with wrap toggle (`W`).
//! - Markdown files (`.md`/`.markdown`): rendered terminal Markdown (`crate::markdown`) with `M` toggle to raw source.
//! - Image files (PNG/JPEG/GIF/WebP/BMP): binary header dimension parser (`WxH`) + metadata summary.
//! - Binary files: classic 16-byte-per-row hex + ASCII dump (first 4 KiB).

use std::fs::File;
use std::io::Read;
use std::path::PathBuf;

use ratatui::text::{Line, Span};

use crate::highlight::{Lang, highlight_line};
use crate::provider::sanitize;
use crate::theme::Theme;

pub const MAX_VIEW_BYTES: usize = 256 * 1024;
pub const MAX_VIEW_LINES: usize = 2_000;
pub const MAX_HEX_BYTES: usize = 4 * 1024;

#[derive(Clone, Debug)]
pub enum ViewBody {
    Text {
        lines: Vec<String>,
        truncated: bool,
        is_markdown: bool,
    },
    Image {
        format: &'static str,
        width: u32,
        height: u32,
    },
    Binary {
        hex_lines: Vec<(String, String, String)>,
        truncated: bool,
    },
    Error(String),
}

#[derive(Clone, Debug)]
pub struct FileView {
    pub title: String,
    pub meta: Vec<(String, String)>,
    pub body: ViewBody,
    /// 0-based file line number corresponding to `lines[0]` (non-zero when opened mid-file).
    pub line_offset: usize,
    pub scroll: u16,
    pub wrap: bool,
    pub render_markdown: bool,
    /// Live in-viewer search query (`/`).
    pub search: String,
    pub search_regex: bool,
    pub search_case: bool,
    pub search_word: bool,
    pub searching: bool,
    /// Line indices (0-based in `body` lines) matching `search`.
    pub matches: Vec<usize>,
    pub match_idx: usize,
    /// Optional 0-based logical line to scroll onto on the next render (accounts for wrapping).
    pub target_line: Option<usize>,
    pub jump_pending: bool,
}

impl FileView {
    pub fn open(path: PathBuf, meta: Vec<(String, String)>) -> Self {
        Self::open_at_line(path, meta, None, None, false, false, false)
    }

    /// Open `path` in `FileView`, optionally centered around 1-based `target_line` (even past the
    /// normal 256 KiB / 2,000-line head cap) and pre-highlighting `initial_query`.
    pub fn open_at_line(
        path: PathBuf,
        mut meta: Vec<(String, String)>,
        target_line: Option<usize>,
        initial_query: Option<&str>,
        search_regex: bool,
        search_case: bool,
        search_word: bool,
    ) -> Self {
        let title = path
            .file_name()
            .map(|n| sanitize(&n.to_string_lossy()))
            .unwrap_or_else(|| sanitize(&path.display().to_string()));
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        let is_markdown = matches!(ext.as_str(), "md" | "markdown");

        let mut line_offset = 0usize;
        let body = if let Some(ln) = target_line.filter(|&l| l > MAX_VIEW_LINES / 2) {
            // Windowed streaming read around a deep target line (up to 32 MiB scan cap).
            match read_windowed_text(&path, ln, is_markdown) {
                Ok((offset, body)) => {
                    line_offset = offset;
                    body
                }
                Err(e) => ViewBody::Error(format!(
                    "cannot read {}: {e}",
                    sanitize(&path.display().to_string())
                )),
            }
        } else {
            let mut buf = Vec::new();
            let read_res = File::open(&path)
                .and_then(|f| f.take((MAX_VIEW_BYTES + 1) as u64).read_to_end(&mut buf));

            match read_res {
                Err(e) => ViewBody::Error(format!(
                    "cannot read {}: {e}",
                    sanitize(&path.display().to_string())
                )),
                Ok(_) => {
                    let truncated_bytes = buf.len() > MAX_VIEW_BYTES;
                    if truncated_bytes {
                        buf.truncate(MAX_VIEW_BYTES);
                    }

                    if let Some((fmt, w, h)) = parse_image_header(&buf) {
                        meta.push(("Image".into(), format!("{fmt} · {w}×{h} px")));
                        ViewBody::Image {
                            format: fmt,
                            width: w,
                            height: h,
                        }
                    } else {
                        let probe = buf.len().min(4096);
                        if buf[..probe].contains(&0) {
                            let hex_truncated = truncated_bytes || buf.len() > MAX_HEX_BYTES;
                            let slice = &buf[..buf.len().min(MAX_HEX_BYTES)];
                            ViewBody::Binary {
                                hex_lines: format_hex_dump(slice),
                                truncated: hex_truncated,
                            }
                        } else {
                            let text = String::from_utf8_lossy(&buf);
                            let mut lines: Vec<String> = Vec::new();
                            let mut line_truncated = false;
                            for raw in text.split('\n') {
                                if lines.len() >= MAX_VIEW_LINES {
                                    line_truncated = true;
                                    break;
                                }
                                let clean = raw.trim_end_matches('\r').replace('\t', "  ");
                                lines.push(sanitize(&clean));
                            }
                            if lines.len() > 1 && lines.last().is_some_and(String::is_empty) {
                                lines.pop();
                            }
                            ViewBody::Text {
                                lines,
                                truncated: truncated_bytes || line_truncated,
                                is_markdown,
                            }
                        }
                    }
                }
            }
        };

        let mut fv = Self {
            title,
            meta,
            body,
            line_offset,
            scroll: 0,
            wrap: true,
            render_markdown: is_markdown && target_line.is_none(),
            search: initial_query.unwrap_or("").trim().to_string(),
            search_regex,
            search_case,
            search_word,
            searching: false,
            matches: Vec::new(),
            match_idx: 0,
            target_line: None,
            jump_pending: false,
        };
        if !fv.search.is_empty() {
            fv.update_search();
        }
        if let Some(ln) = target_line {
            let local_idx = ln.saturating_sub(1).saturating_sub(fv.line_offset);
            if let Some(pos) = fv.matches.iter().position(|&m| m == local_idx) {
                fv.match_idx = pos;
                fv.jump_to_current_match();
            } else {
                fv.target_line = Some(local_idx);
                fv.jump_pending = true;
                fv.scroll = (local_idx as u16).saturating_sub(2);
            }
        }
        fv
    }

    /// Recompute matches for `self.search` and jump to the first hit.
    pub fn update_search(&mut self) {
        self.matches.clear();
        self.match_idx = 0;
        let q = self.search.trim();
        if q.is_empty() {
            return;
        }
        let matcher = crate::provider::find::Matcher::compile(
            q,
            self.search_regex,
            self.search_case,
            self.search_word,
        )
        .ok();
        let q_lower = q.to_ascii_lowercase();
        match &self.body {
            ViewBody::Text { lines, .. } => {
                // Switch markdown to raw mode when searching so line numbers match exact hits.
                if self.render_markdown {
                    self.render_markdown = false;
                }
                for (i, line) in lines.iter().enumerate() {
                    let matched = match &matcher {
                        Some(m) => m.find_span(line).is_some(),
                        None => line.to_ascii_lowercase().contains(&q_lower),
                    };
                    if matched {
                        self.matches.push(i);
                    }
                }
            }
            ViewBody::Binary { hex_lines, .. } => {
                for (i, (off, hex, ascii)) in hex_lines.iter().enumerate() {
                    if off.to_ascii_lowercase().contains(&q_lower)
                        || hex.to_ascii_lowercase().contains(&q_lower)
                        || ascii.to_ascii_lowercase().contains(&q_lower)
                    {
                        self.matches.push(i);
                    }
                }
            }
            _ => {}
        }
        self.jump_to_current_match();
    }

    pub fn next_match(&mut self, forward: bool) {
        if self.matches.is_empty() {
            return;
        }
        if forward {
            self.match_idx = (self.match_idx + 1) % self.matches.len();
        } else if self.match_idx == 0 {
            self.match_idx = self.matches.len() - 1;
        } else {
            self.match_idx -= 1;
        }
        self.jump_to_current_match();
    }

    fn jump_to_current_match(&mut self) {
        if let Some(&line_idx) = self.matches.get(self.match_idx) {
            self.target_line = Some(line_idx);
            self.jump_pending = true;
            self.scroll = (line_idx as u16).saturating_sub(2);
        }
    }

    pub fn clear_search(&mut self) {
        self.search.clear();
        self.search_regex = false;
        self.search_case = false;
        self.search_word = false;
        self.searching = false;
        self.matches.clear();
        self.match_idx = 0;
        self.target_line = None;
        self.jump_pending = false;
    }

    pub fn is_markdown(&self) -> bool {
        matches!(
            self.body,
            ViewBody::Text {
                is_markdown: true,
                ..
            }
        )
    }

    pub fn mode_badge(&self) -> String {
        match &self.body {
            ViewBody::Text {
                is_markdown: true, ..
            } if self.render_markdown => "Markdown".into(),
            ViewBody::Text { lines, .. } => {
                let first = lines.first().map(String::as_str);
                let lang = Lang::detect(Some(&self.title), first);
                let wrap = if self.wrap { "wrap" } else { "nowrap" };
                format!("{lang:?} · {wrap}")
            }
            ViewBody::Image {
                format,
                width,
                height,
            } => format!("{format} {width}×{height}"),
            ViewBody::Binary { .. } => "Hex".into(),
            ViewBody::Error(_) => "Error".into(),
        }
    }

    /// Render the file viewer body into styled lines sized for `width` terminal cells.
    #[allow(dead_code)]
    pub fn render_lines(&self, width: usize, t: &Theme) -> Vec<Line<'static>> {
        self.render_lines_tracking(width, t).0
    }

    /// Render the file viewer body AND return the exact visual row index of the active search
    /// match / target line (accounting for wrapped lines and metadata header rows).
    pub fn render_lines_tracking(&self, width: usize, t: &Theme) -> (Vec<Line<'static>>, Option<u16>) {
        let width = width.max(20);
        let mut out = Vec::new();
        let track_idx = self.matches.get(self.match_idx).copied().or(self.target_line);
        let mut tracked_row: Option<u16> = None;

        // Compact metadata header strip (Mode, Size, Modified, etc.).
        let summary: Vec<Span<'static>> = self
            .meta
            .iter()
            .filter(|(k, _)| {
                matches!(
                    k.as_str(),
                    "Size" | "Mode" | "Modified" | "Image" | "Target"
                )
            })
            .enumerate()
            .flat_map(|(i, (k, v))| {
                let mut parts = Vec::new();
                if i > 0 {
                    parts.push(Span::styled("  ·  ", t.dim));
                }
                parts.push(Span::styled(format!("{k}: "), t.label));
                parts.push(Span::styled(sanitize(v), t.panel));
                parts
            })
            .collect();
        if !summary.is_empty() {
            let mut row = vec![Span::raw(" ")];
            row.extend(summary);
            out.push(Line::from(row));
            out.push(Line::styled("─".repeat(width), t.border));
        }

        match &self.body {
            ViewBody::Error(msg) => {
                out.push(Line::raw(""));
                out.push(Line::styled(format!(" ✗ {msg}"), t.bad));
            }
            ViewBody::Image {
                format,
                width: w,
                height: h,
            } => {
                out.push(Line::raw(""));
                out.push(Line::from(vec![
                    Span::styled(" Format      ", t.label),
                    Span::styled(*format, t.header),
                ]));
                out.push(Line::from(vec![
                    Span::styled(" Dimensions  ", t.label),
                    Span::styled(format!("{w} × {h} px"), t.ok),
                ]));
                if *h > 0 {
                    let mp = (*w as f64 * *h as f64) / 1_000_000.0;
                    out.push(Line::from(vec![
                        Span::styled(" Resolution  ", t.label),
                        Span::styled(
                            format!("{mp:.2} MP (ratio {:.2}:1)", *w as f64 / *h as f64),
                            t.panel,
                        ),
                    ]));
                }
                for (k, v) in &self.meta {
                    if k != "Image" {
                        out.push(Line::from(vec![
                            Span::styled(format!(" {:<11} ", sanitize(k)), t.label),
                            Span::styled(sanitize(v), t.panel),
                        ]));
                    }
                }
                out.push(Line::raw(""));
                out.push(Line::styled(
                    " Tip: Close (Esc) and press Ctrl+A in Files to hand this file to Rusty.",
                    t.dim,
                ));
            }
            ViewBody::Binary {
                hex_lines,
                truncated,
            } => {
                for (idx, (off, hex, ascii)) in hex_lines.iter().enumerate() {
                    if track_idx == Some(idx) {
                        tracked_row = Some(out.len().min(u16::MAX as usize) as u16);
                    }
                    out.push(Line::from(vec![
                        Span::styled(format!(" {off}  "), t.dim),
                        Span::styled(format!("{hex:<48}  "), t.panel),
                        Span::styled(format!("|{ascii}|"), t.syn_string),
                    ]));
                }
                if *truncated {
                    out.push(Line::raw(""));
                    out.push(Line::styled(
                        format!(
                            " … binary preview capped at first {} KiB",
                            MAX_HEX_BYTES / 1024
                        ),
                        t.dim,
                    ));
                }
            }
            ViewBody::Text {
                lines,
                truncated,
                is_markdown,
            } => {
                if *is_markdown && self.render_markdown {
                    let joined = lines.join("\n");
                    out.extend(crate::markdown::render(&joined, width, t));
                } else {
                    let first = lines.first().map(String::as_str);
                    let lang = Lang::detect(Some(&self.title), first);
                    let max_line_no = self.line_offset + lines.len().max(1);
                    let num_w = max_line_no.to_string().len().max(3);
                    let gutter_w = 1 + num_w + 3; // " 123 │ "
                    let code_w = width.saturating_sub(gutter_w).max(10);

                    if lines.is_empty() {
                        out.push(Line::styled(" (empty file)", t.dim));
                    } else if self.wrap {
                        let active_hit = self.matches.get(self.match_idx).copied();
                        for (idx, raw) in lines.iter().enumerate() {
                            if track_idx == Some(idx) {
                                tracked_row = Some(out.len().min(u16::MAX as usize) as u16);
                            }
                            let is_hit = !self.search.trim().is_empty()
                                && self.matches.binary_search(&idx).is_ok();
                            let gutter_style = if active_hit == Some(idx) {
                                t.title_active
                            } else if is_hit {
                                t.marked
                            } else {
                                t.dim
                            };
                            let gutter_first =
                                format!(" {:>w$} │ ", self.line_offset + idx + 1, w = num_w);
                            let gutter_cont = format!(" {:>w$} · ", "", w = num_w);
                            let wrapped = crate::highlight::render_code_lines_with_lang(
                                raw,
                                lang,
                                width,
                                &gutter_first,
                                gutter_style,
                                t.panel,
                                t,
                            );
                            for (wi, mut wl) in wrapped.into_iter().enumerate() {
                                if wi > 0
                                    && let Some(first_span) = wl.spans.first_mut()
                                {
                                    first_span.content = gutter_cont.clone().into();
                                }
                                out.push(wl);
                            }
                        }
                    } else {
                        let active_hit = self.matches.get(self.match_idx).copied();
                        for (idx, raw) in lines.iter().enumerate() {
                            if track_idx == Some(idx) {
                                tracked_row = Some(out.len().min(u16::MAX as usize) as u16);
                            }
                            let is_hit = !self.search.trim().is_empty()
                                && self.matches.binary_search(&idx).is_ok();
                            let gutter_style = if active_hit == Some(idx) {
                                t.title_active
                            } else if is_hit {
                                t.marked
                            } else {
                                t.dim
                            };
                            let clipped: String = if raw.chars().count() > code_w {
                                raw.chars()
                                    .take(code_w.saturating_sub(1))
                                    .chain(['…'])
                                    .collect()
                            } else {
                                raw.clone()
                            };
                            let mut spans = vec![Span::styled(
                                format!(" {:>w$} │ ", self.line_offset + idx + 1, w = num_w),
                                gutter_style,
                            )];
                            spans.extend(highlight_line(&clipped, lang, t.panel, t));
                            out.push(Line::from(spans));
                        }
                    }
                }
                if *truncated {
                    out.push(Line::raw(""));
                    out.push(Line::styled(
                        format!(
                            " … preview capped at {} KiB / {} lines (press F4 to open in editor)",
                            MAX_VIEW_BYTES / 1024,
                            MAX_VIEW_LINES
                        ),
                        t.dim,
                    ));
                }
            }
        }
        (out, tracked_row)
    }
}

/// Stream a bounded line window centered around 1-based `target_line` for large text/log files.
fn read_windowed_text(
    path: &std::path::Path,
    target_line: usize,
    is_markdown: bool,
) -> std::io::Result<(usize, ViewBody)> {
    use std::io::{BufRead, BufReader};

    const MAX_SCAN_BYTES: u64 = 32 * 1024 * 1024;
    let file = File::open(path)?;
    let mut reader = BufReader::new(file.take(MAX_SCAN_BYTES));
    let start_idx = target_line.saturating_sub(1).saturating_sub(200);
    let mut lines: Vec<String> = Vec::new();
    let mut cur = 0usize;
    let mut bytes_kept = 0usize;
    let mut truncated = start_idx > 0;
    let mut raw_buf = Vec::new();

    loop {
        raw_buf.clear();
        let n = reader.read_until(b'\n', &mut raw_buf)?;
        if n == 0 {
            break;
        }
        if cur == 0 && raw_buf[..raw_buf.len().min(4096)].contains(&0) {
            let slice = &raw_buf[..raw_buf.len().min(MAX_HEX_BYTES)];
            return Ok((
                0,
                ViewBody::Binary {
                    hex_lines: format_hex_dump(slice),
                    truncated: true,
                },
            ));
        }
        if cur >= start_idx {
            if lines.len() >= MAX_VIEW_LINES || bytes_kept + raw_buf.len() > MAX_VIEW_BYTES {
                truncated = true;
                break;
            }
            bytes_kept += raw_buf.len();
            let s = String::from_utf8_lossy(&raw_buf);
            let clean = s
                .trim_end_matches('\n')
                .trim_end_matches('\r')
                .replace('\t', "  ");
            lines.push(sanitize(&clean));
        }
        cur += 1;
    }

    Ok((
        start_idx,
        ViewBody::Text {
            lines,
            truncated,
            is_markdown,
        },
    ))
}

/// Pure-Rust binary header parser for PNG, JPEG, GIF, WebP, and BMP image dimensions.
pub fn parse_image_header(bytes: &[u8]) -> Option<(&'static str, u32, u32)> {
    // 1. PNG: 8-byte signature + IHDR chunk (width at 16..20, height at 20..24 BE).
    if bytes.len() >= 24 && bytes.starts_with(b"\x89PNG\r\n\x1a\n") && &bytes[12..16] == b"IHDR" {
        let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        if w > 0 && h > 0 {
            return Some(("PNG", w, h));
        }
    }

    // 2. GIF: "GIF87a" or "GIF89a" + LE u16 width/height at 6..10.
    if bytes.len() >= 10 && (bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) {
        let w = u16::from_le_bytes([bytes[6], bytes[7]]) as u32;
        let h = u16::from_le_bytes([bytes[8], bytes[9]]) as u32;
        if w > 0 && h > 0 {
            return Some(("GIF", w, h));
        }
    }

    // 3. BMP: "BM" + DIB header width/height (LE i32 at 18..26).
    if bytes.len() >= 26 && bytes.starts_with(b"BM") {
        let w = i32::from_le_bytes([bytes[18], bytes[19], bytes[20], bytes[21]]).unsigned_abs();
        let h = i32::from_le_bytes([bytes[22], bytes[23], bytes[24], bytes[25]]).unsigned_abs();
        if w > 0 && h > 0 {
            return Some(("BMP", w, h));
        }
    }

    // 4. WebP: "RIFF" + len + "WEBP" + VP8/VP8L/VP8X chunk.
    if bytes.len() >= 30 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        let chunk = &bytes[12..16];
        if chunk == b"VP8X" {
            let w = 1 + (bytes[24] as u32 | ((bytes[25] as u32) << 8) | ((bytes[26] as u32) << 16));
            let h = 1 + (bytes[27] as u32 | ((bytes[28] as u32) << 8) | ((bytes[29] as u32) << 16));
            return Some(("WebP", w, h));
        }
        if chunk == b"VP8 " && bytes[23..26] == [0x9d, 0x01, 0x2a] {
            let w = (u16::from_le_bytes([bytes[26], bytes[27]]) & 0x3fff) as u32;
            let h = (u16::from_le_bytes([bytes[28], bytes[29]]) & 0x3fff) as u32;
            if w > 0 && h > 0 {
                return Some(("WebP", w, h));
            }
        }
        if chunk == b"VP8L" && bytes[20] == 0x2f {
            let bits = u32::from_le_bytes([bytes[21], bytes[22], bytes[23], bytes[24]]);
            let w = (bits & 0x3fff) + 1;
            let h = ((bits >> 14) & 0x3fff) + 1;
            return Some(("WebP", w, h));
        }
    }

    // 5. JPEG: SOI (0xFF 0xD8), walk segments until SOF0..SOF15 (excluding DHT/JPG/DAC).
    if bytes.len() >= 4 && bytes[0] == 0xFF && bytes[1] == 0xD8 {
        let mut i = 2usize;
        while i + 4 <= bytes.len() {
            if bytes[i] != 0xFF {
                i += 1;
                continue;
            }
            while i < bytes.len() && bytes[i] == 0xFF {
                i += 1;
            }
            if i >= bytes.len() {
                break;
            }
            let marker = bytes[i];
            i += 1;
            // Standalone markers without length.
            if matches!(marker, 0x01 | 0xD0..=0xD9) {
                continue;
            }
            if i + 2 > bytes.len() {
                break;
            }
            let seg_len = u16::from_be_bytes([bytes[i], bytes[i + 1]]) as usize;
            if seg_len < 2 || i + seg_len > bytes.len() {
                break;
            }
            let is_sof = matches!(
                marker,
                0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
            );
            if is_sof && seg_len >= 7 {
                let h = u16::from_be_bytes([bytes[i + 3], bytes[i + 4]]) as u32;
                let w = u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]) as u32;
                if w > 0 && h > 0 {
                    return Some(("JPEG", w, h));
                }
            }
            i += seg_len;
        }
    }

    None
}

fn format_hex_dump(bytes: &[u8]) -> Vec<(String, String, String)> {
    bytes
        .chunks(16)
        .enumerate()
        .map(|(row, chunk)| {
            let offset = format!("{:08x}", row * 16);
            let mut hex = String::with_capacity(48);
            let mut ascii = String::with_capacity(16);
            for (idx, &b) in chunk.iter().enumerate() {
                if idx == 8 {
                    hex.push(' ');
                }
                hex.push_str(&format!("{b:02x} "));
                ascii.push(if (0x20..=0x7e).contains(&b) {
                    b as char
                } else {
                    '.'
                });
            }
            (offset, hex.trim_end().to_string(), ascii)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_png_gif_and_jpeg_image_headers() {
        // Minimal PNG header (640x480).
        let mut png = Vec::new();
        png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&640u32.to_be_bytes());
        png.extend_from_slice(&480u32.to_be_bytes());
        assert_eq!(parse_image_header(&png), Some(("PNG", 640, 480)));

        // Minimal GIF89a header (320x200).
        let mut gif = b"GIF89a".to_vec();
        gif.extend_from_slice(&320u16.to_le_bytes());
        gif.extend_from_slice(&200u16.to_le_bytes());
        assert_eq!(parse_image_header(&gif), Some(("GIF", 320, 200)));

        // Minimal JPEG SOI + SOF0 (1920x1080).
        let jpeg: Vec<u8> = vec![
            0xFF, 0xD8, // SOI
            0xFF, 0xC0, // SOF0
            0x00, 0x0B, // length 11
            0x08, // precision
            0x04, 0x38, // height = 1080
            0x07, 0x80, // width = 1920
            0x03, 0x01, 0x11, 0x00,
        ];
        assert_eq!(parse_image_header(&jpeg), Some(("JPEG", 1920, 1080)));
    }

    #[test]
    fn opens_code_markdown_image_and_binary_files_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let t = Theme::rusty();

        let rs = dir.path().join("demo.rs");
        std::fs::write(&rs, "fn main() {\n    println!(\"hi\");\n}\n").unwrap();
        let fv = FileView::open(rs, vec![("Mode".into(), "-rw-r--r--".into())]);
        assert!(matches!(
            fv.body,
            ViewBody::Text {
                is_markdown: false,
                ..
            }
        ));
        let rendered = fv.render_lines(70, &t);
        let text: String = rendered
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("println!"), "{text}");
        assert!(text.contains("-rw-r--r--"), "{text}");

        let md = dir.path().join("README.md");
        std::fs::write(&md, "# Hello\n\n- **Bold** item\n").unwrap();
        let fv_md = FileView::open(md, vec![]);
        assert!(fv_md.is_markdown() && fv_md.render_markdown);
        let md_text: String = fv_md
            .render_lines(60, &t)
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(md_text.contains("• Bold item"), "{md_text}");

        let bin = dir.path().join("prog.bin");
        std::fs::write(
            &bin,
            b"\x7fELF\x02\x01\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00",
        )
        .unwrap();
        let fv_bin = FileView::open(bin, vec![]);
        assert!(matches!(fv_bin.body, ViewBody::Binary { .. }));
        let bin_text: String = fv_bin
            .render_lines(76, &t)
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(bin_text.contains("7f 45 4c 46"), "{bin_text}");
        assert!(bin_text.contains("|.ELF"), "{bin_text}");
    }

    #[test]
    fn open_at_line_centers_window_on_deep_lines_with_real_line_numbers() {
        let dir = tempfile::tempdir().unwrap();
        let big = dir.path().join("big.log");
        let mut content = String::new();
        for i in 1..=2600 {
            if i == 2500 {
                content.push_str("ERROR: needle_found_here\n");
            } else {
                content.push_str(&format!("info line {i}\n"));
            }
        }
        std::fs::write(&big, content).unwrap();

        let fv = FileView::open_at_line(
            big,
            vec![],
            Some(2500),
            Some("needle_found_here"),
            false,
            false,
            false,
        );
        assert!(fv.line_offset > 2000, "expected mid-file offset, got {}", fv.line_offset);
        assert_eq!(fv.matches.len(), 1);
        assert_eq!(fv.line_offset + fv.matches[0] + 1, 2500);

        let t = crate::theme::Theme::rusty();
        let rendered: String = fv
            .render_lines(80, &t)
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("2500 │ ERROR: needle_found_here"), "{rendered}");
    }
}
