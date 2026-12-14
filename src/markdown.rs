//! Lightweight, streaming-safe terminal Markdown renderer for the Agent panel.
//!
//! Renders headings, fenced code blocks, aligned pipe tables, bullet/numbered lists,
//! horizontal rules, and inline `**bold**`, `` `code` ``, and `*italic*` spans into
//! `ratatui::text::Line<'static>` using semantic `Theme` roles only (so it matches both
//! Rusty and Classic Norton Commander skins).

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::theme::Theme;

/// Render Markdown text wrapped to `max_w` terminal cells, with a 1-cell left margin.
pub fn render(input: &str, max_w: usize, t: &Theme) -> Vec<Line<'static>> {
    let max_w = max_w.max(12);
    let clean = sanitize_multiline(input);
    let raw_lines: Vec<&str> = clean.split('\n').collect();
    let mut out: Vec<Line<'static>> = Vec::new();
    let mut i = 0;

    while i < raw_lines.len() {
        let line = raw_lines[i];
        let trimmed = line.trim();

        // 1. Fenced code block: ```lang ... ```
        if let Some(fence_rest) = trimmed.strip_prefix("```") {
            let lang = fence_rest.trim();
            if !lang.is_empty() {
                out.push(Line::from(vec![
                    Span::raw(" "),
                    Span::styled(format!("┌─ {lang} "), t.dim),
                ]));
            }
            i += 1;
            let mut block_lines: Vec<&str> = Vec::new();
            while i < raw_lines.len() {
                let code_line = raw_lines[i];
                if code_line.trim().starts_with("```") {
                    i += 1;
                    break;
                }
                block_lines.push(code_line);
                i += 1;
            }
            if !block_lines.is_empty() {
                let joined = block_lines.join("\n");
                let hint = (!lang.is_empty()).then_some(lang);
                out.extend(crate::highlight::render_code_lines(
                    &joined, hint, max_w, " │ ", t.border, t.panel, t,
                ));
            }
            continue;
        }

        // 2. Pipe table: header row + |---| separator row + body rows
        if is_table_row(trimmed) && i + 1 < raw_lines.len() && is_table_sep(raw_lines[i + 1].trim())
        {
            let header = split_table_row(trimmed);
            i += 2;
            let mut body: Vec<Vec<String>> = Vec::new();
            while i < raw_lines.len() && is_table_row(raw_lines[i].trim()) {
                body.push(split_table_row(raw_lines[i].trim()));
                i += 1;
            }
            render_table(&header, &body, max_w, t, &mut out);
            continue;
        }

        // 3. Blank line
        if trimmed.is_empty() {
            out.push(Line::raw(""));
            i += 1;
            continue;
        }

        // 4. Horizontal rule (---, ***, ___)
        if is_hr(trimmed) {
            out.push(Line::from(vec![
                Span::raw(" "),
                Span::styled("─".repeat(max_w.saturating_sub(2).min(48)), t.border),
            ]));
            i += 1;
            continue;
        }

        // 5. Headings (# .. ####)
        if let Some(heading_text) = strip_heading(trimmed) {
            let spans = parse_inline(heading_text, t.header, t);
            for mut wl in wrap_styled_spans(spans, max_w.saturating_sub(1)) {
                wl.spans.insert(0, Span::raw(" "));
                out.push(wl);
            }
            i += 1;
            continue;
        }

        // 6. Unordered list item (- , * , + )
        if let Some((indent_cols, rest)) = strip_bullet(line) {
            let pad = " ".repeat(1 + indent_cols);
            let bullet = Span::styled("• ", t.border_active);
            let cont_pad = " ".repeat(1 + indent_cols + 2);
            let avail = max_w.saturating_sub(1 + indent_cols + 2).max(8);
            let spans = parse_inline(rest, t.panel, t);
            let wrapped = wrap_styled_spans(spans, avail);
            for (idx, mut wl) in wrapped.into_iter().enumerate() {
                if idx == 0 {
                    wl.spans.insert(0, bullet.clone());
                    wl.spans.insert(0, Span::raw(pad.clone()));
                } else {
                    wl.spans.insert(0, Span::raw(cont_pad.clone()));
                }
                out.push(wl);
            }
            i += 1;
            continue;
        }

        // 7. Ordered list item (1. , 2) )
        if let Some((indent_cols, marker, rest)) = strip_numbered(line) {
            let pad = " ".repeat(1 + indent_cols);
            let marker_w = marker.chars().count() + 1;
            let cont_pad = " ".repeat(1 + indent_cols + marker_w);
            let avail = max_w.saturating_sub(1 + indent_cols + marker_w).max(8);
            let spans = parse_inline(rest, t.panel, t);
            let wrapped = wrap_styled_spans(spans, avail);
            for (idx, mut wl) in wrapped.into_iter().enumerate() {
                if idx == 0 {
                    wl.spans
                        .insert(0, Span::styled(format!("{marker} "), t.border_active));
                    wl.spans.insert(0, Span::raw(pad.clone()));
                } else {
                    wl.spans.insert(0, Span::raw(cont_pad.clone()));
                }
                out.push(wl);
            }
            i += 1;
            continue;
        }

        // 8. Blockquote (> ...)
        if let Some(quoted) = trimmed
            .strip_prefix("> ")
            .or_else(|| trimmed.strip_prefix('>'))
        {
            let avail = max_w.saturating_sub(3).max(8);
            let spans = parse_inline(quoted.trim_start(), t.dim, t);
            for mut wl in wrap_styled_spans(spans, avail) {
                wl.spans.insert(0, Span::styled("│ ", t.border));
                wl.spans.insert(0, Span::raw(" "));
                out.push(wl);
            }
            i += 1;
            continue;
        }

        // 9. Normal paragraph line
        let spans = parse_inline(line, t.panel, t);
        for mut wl in wrap_styled_spans(spans, max_w.saturating_sub(1)) {
            wl.spans.insert(0, Span::raw(" "));
            out.push(wl);
        }
        i += 1;
    }

    if out.is_empty() {
        out.push(Line::raw(""));
    }
    out
}

/// Sanitize control and invisible bidi/format chars from model output while keeping newlines and tabs readable.
pub fn sanitize_multiline(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\n' => out.push('\n'),
            '\r' => {}
            '\t' => out.push_str("  "),
            c if c.is_control() || crate::provider::is_unsafe_format_char(c) => out.push('?'),
            c => out.push(c),
        }
    }
    out
}

fn is_hr(trimmed: &str) -> bool {
    if trimmed.len() < 3 {
        return false;
    }
    let chars: Vec<char> = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
    chars.len() >= 3
        && (chars.iter().all(|&c| c == '-')
            || chars.iter().all(|&c| c == '*')
            || chars.iter().all(|&c| c == '_'))
}

fn strip_heading(trimmed: &str) -> Option<&str> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&hashes) {
        let rest = &trimmed[hashes..];
        if rest.starts_with(' ') {
            return Some(rest.trim());
        }
    }
    None
}

fn strip_bullet(line: &str) -> Option<(usize, &str)> {
    let leading = line.bytes().take_while(|&b| b == b' ').count();
    let rest = &line[leading..];
    for prefix in ["- ", "* ", "+ ", "• "] {
        if let Some(after) = rest.strip_prefix(prefix) {
            return Some((leading.min(6), after.trim_start()));
        }
    }
    None
}

fn strip_numbered(line: &str) -> Option<(usize, &str, &str)> {
    let leading = line.bytes().take_while(|&b| b == b' ').count();
    let rest = &line[leading..];
    let digits = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits == 0 || digits > 3 {
        return None;
    }
    let after_digits = &rest[digits..];
    if let Some(after) = after_digits
        .strip_prefix(". ")
        .or_else(|| after_digits.strip_prefix(") "))
    {
        return Some((leading.min(6), &rest[..=digits], after.trim_start()));
    }
    None
}

fn is_table_row(trimmed: &str) -> bool {
    trimmed.starts_with('|') && trimmed.len() >= 3 && trimmed[1..].contains('|')
}

fn is_table_sep(trimmed: &str) -> bool {
    if !trimmed.contains('-') {
        return false;
    }
    let cells = split_table_row(trimmed);
    !cells.is_empty()
        && cells.iter().all(|c| {
            let s = c.trim();
            !s.is_empty() && s.chars().all(|ch| matches!(ch, '-' | ':' | ' ')) && s.contains('-')
        })
}

fn split_table_row(trimmed: &str) -> Vec<String> {
    let inner = trimmed
        .strip_prefix('|')
        .unwrap_or(trimmed)
        .strip_suffix('|')
        .unwrap_or(trimmed.strip_prefix('|').unwrap_or(trimmed));
    inner.split('|').map(|s| s.trim().to_string()).collect()
}

fn display_width(s: &str) -> usize {
    Span::raw(s).width()
}

fn char_display_width(ch: char) -> usize {
    let mut buf = [0u8; 4];
    display_width(ch.encode_utf8(&mut buf))
}

fn spans_display_width(spans: &[Span<'_>]) -> usize {
    spans.iter().map(Span::width).sum()
}

fn render_table(
    header: &[String],
    body: &[Vec<String>],
    max_w: usize,
    t: &Theme,
    out: &mut Vec<Line<'static>>,
) {
    let cols = header
        .len()
        .max(body.iter().map(Vec::len).max().unwrap_or(0));
    if cols == 0 {
        return;
    }

    // Measure visible terminal cell width of each column (after stripping inline markdown markers,
    // and accounting for double-width Unicode glyphs like emojis).
    let mut widths = vec![3usize; cols];
    for (c, cell) in header.iter().enumerate() {
        let w = spans_display_width(&parse_inline(cell, t.header, t));
        widths[c] = widths[c].max(w);
    }
    for row in body {
        for (c, cell) in row.iter().enumerate() {
            let w = spans_display_width(&parse_inline(cell, t.panel, t));
            widths[c] = widths[c].max(w);
        }
    }

    // Fit table cleanly within available panel width: " " + col0 + " │ " + col1 ...
    let sep_total = 3 * cols.saturating_sub(1);
    let budget = max_w.saturating_sub(2 + sep_total).max(cols * 4);
    let sum: usize = widths.iter().sum();
    if sum > budget {
        // Proportionally shrink widest columns down to fit budget (minimum 5 cells each).
        let mut excess = sum - budget;
        while excess > 0 {
            let Some((idx, &w)) = widths.iter().enumerate().max_by_key(|&(_, w)| *w) else {
                break;
            };
            if w <= 5 {
                break;
            }
            widths[idx] -= 1;
            excess -= 1;
        }
    }

    let push_row = |cells: &[String], base_style: Style, out: &mut Vec<Line<'static>>| {
        let mut spans: Vec<Span<'static>> = vec![Span::raw(" ")];
        for (c, &w) in widths.iter().enumerate() {
            if c > 0 {
                spans.push(Span::styled(" │ ", t.border));
            }
            let raw = cells.get(c).map(String::as_str).unwrap_or("");
            let styled = parse_inline(raw, base_style, t);
            let fitted = fit_spans_to_width(styled, w, base_style);
            spans.extend(fitted);
        }
        out.push(Line::from(spans));
    };

    push_row(header, t.header, out);
    // Separator rule: ─────┼─────
    let mut sep_spans = vec![Span::raw(" ")];
    for (c, &w) in widths.iter().enumerate() {
        if c > 0 {
            sep_spans.push(Span::styled("─┼─", t.border));
        }
        sep_spans.push(Span::styled("─".repeat(w), t.border));
    }
    out.push(Line::from(sep_spans));

    for row in body {
        push_row(row, t.panel, out);
    }
}

/// Truncate or right-pad a list of styled spans to occupy exactly `width` terminal cells.
fn fit_spans_to_width(
    spans: Vec<Span<'static>>,
    width: usize,
    pad_style: Style,
) -> Vec<Span<'static>> {
    let total = spans_display_width(&spans);
    if total <= width {
        let mut out = spans;
        if total < width {
            out.push(Span::styled(" ".repeat(width - total), pad_style));
        }
        return out;
    }
    let keep = width.saturating_sub(1);
    let mut used = 0usize;
    let mut out = Vec::new();
    for s in spans {
        if used >= keep {
            break;
        }
        let mut taken = String::new();
        for ch in s.content.chars() {
            let cw = char_display_width(ch);
            if used + cw > keep {
                break;
            }
            taken.push(ch);
            used += cw;
        }
        if !taken.is_empty() {
            out.push(Span::styled(taken, s.style));
        }
    }
    if width > 0 {
        out.push(Span::styled("…", pad_style));
        used += 1;
        if used < width {
            out.push(Span::styled(" ".repeat(width - used), pad_style));
        }
    }
    out
}

/// Parse inline `` `code` `` spans nested inside bold or italic text so `` **`foo`** ``
/// renders as bold/italic code without leaking literal backticks.
fn push_inline_with_code(
    inner: &str,
    text_style: Style,
    code_style: Style,
    spans: &mut Vec<Span<'static>>,
) {
    let bytes = inner.as_bytes();
    let mut i = 0;
    let mut buf = String::new();
    while i < bytes.len() {
        if bytes[i] == b'`'
            && let Some(end_rel) = inner[i + 1..].find('`')
            && end_rel > 0
        {
            if !buf.is_empty() {
                spans.push(Span::styled(std::mem::take(&mut buf), text_style));
            }
            let code = &inner[i + 1..i + 1 + end_rel];
            spans.push(Span::styled(code.to_string(), code_style));
            i += end_rel + 2;
            continue;
        }
        let ch = inner[i..].chars().next().unwrap();
        buf.push(ch);
        i += ch.len_utf8();
    }
    if !buf.is_empty() {
        spans.push(Span::styled(buf, text_style));
    }
}

/// Parse inline Markdown (`**bold**`, `` `code` ``, `*italic*`) into styled spans.
fn parse_inline(text: &str, base: Style, t: &Theme) -> Vec<Span<'static>> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut buf = String::new();
    let bytes = text.as_bytes();
    let mut i = 0;

    let flush = |buf: &mut String, spans: &mut Vec<Span<'static>>, style: Style| {
        if !buf.is_empty() {
            spans.push(Span::styled(std::mem::take(buf), style));
        }
    };

    let bold_style = t.dir.add_modifier(Modifier::BOLD);
    let code_style = t.link;
    let italic_style = base.add_modifier(Modifier::ITALIC);

    while i < bytes.len() {
        // Inline code: `...`
        if bytes[i] == b'`'
            && let Some(end_rel) = text[i + 1..].find('`')
            && end_rel > 0
        {
            flush(&mut buf, &mut spans, base);
            let inner = &text[i + 1..i + 1 + end_rel];
            spans.push(Span::styled(inner.to_string(), code_style));
            i += end_rel + 2;
            continue;
        }

        // Bold: **...** (also parses nested `code`)
        if bytes[i..].starts_with(b"**")
            && let Some(end_rel) = text[i + 2..].find("**")
            && end_rel > 0
        {
            let inner = &text[i + 2..i + 2 + end_rel];
            if !inner.starts_with(' ') && !inner.ends_with(' ') {
                flush(&mut buf, &mut spans, base);
                push_inline_with_code(
                    inner,
                    bold_style,
                    code_style.add_modifier(Modifier::BOLD),
                    &mut spans,
                );
                i += end_rel + 4;
                continue;
            }
        }

        // Italic: *...* (avoid breaking globs like `*.rs` or math `2 * 3`; parses nested `code`)
        if bytes[i] == b'*'
            && !bytes[i..].starts_with(b"**")
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
            && let Some(end_rel) = text[i + 1..].find('*')
            && end_rel > 0
        {
            let inner = &text[i + 1..i + 1 + end_rel];
            if !inner.starts_with(' ') && !inner.ends_with(' ') && !inner.contains('*') {
                flush(&mut buf, &mut spans, base);
                push_inline_with_code(
                    inner,
                    italic_style,
                    code_style.add_modifier(Modifier::ITALIC),
                    &mut spans,
                );
                i += end_rel + 2;
                continue;
            }
        }

        // Advance one UTF-8 character safely.
        let ch = text[i..].chars().next().unwrap();
        buf.push(ch);
        i += ch.len_utf8();
    }
    flush(&mut buf, &mut spans, base);
    if spans.is_empty() {
        spans.push(Span::styled(String::new(), base));
    }
    spans
}

/// Word-wrap a sequence of styled spans to `max_w` terminal display cells.
fn wrap_styled_spans(spans: Vec<Span<'static>>, max_w: usize) -> Vec<Line<'static>> {
    let max_w = max_w.max(8);
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut cur_spans: Vec<Span<'static>> = Vec::new();
    let mut cur_w = 0usize;

    let push_styled = |cur_spans: &mut Vec<Span<'static>>, piece: String, style: Style| {
        if piece.is_empty() {
            return;
        }
        if let Some(last) = cur_spans.last_mut()
            && last.style == style
        {
            let mut merged = last.content.to_string();
            merged.push_str(&piece);
            last.content = merged.into();
        } else {
            cur_spans.push(Span::styled(piece, style));
        }
    };

    for span in spans {
        let style = span.style;
        for token in span.content.split_inclusive(' ') {
            let tlen = display_width(token);
            if cur_w > 0 && cur_w + tlen > max_w {
                lines.push(Line::from(std::mem::take(&mut cur_spans)));
                cur_w = 0;
            }
            let token_trim = if cur_w == 0 {
                token.trim_start_matches(' ')
            } else {
                token
            };
            let rem_len = display_width(token_trim);
            if rem_len > max_w {
                let mut chunk = String::new();
                let mut chunk_w = 0usize;
                for ch in token_trim.chars() {
                    let cw = char_display_width(ch);
                    if cur_w + chunk_w + cw > max_w && cur_w + chunk_w > 0 {
                        push_styled(&mut cur_spans, std::mem::take(&mut chunk), style);
                        lines.push(Line::from(std::mem::take(&mut cur_spans)));
                        cur_w = 0;
                        chunk_w = 0;
                    }
                    chunk.push(ch);
                    chunk_w += cw;
                }
                push_styled(&mut cur_spans, chunk, style);
                cur_w += chunk_w;
            } else {
                push_styled(&mut cur_spans, token_trim.to_string(), style);
                cur_w += rem_len;
            }
        }
    }

    if !cur_spans.is_empty() || lines.is_empty() {
        lines.push(Line::from(cur_spans));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flat(lines: &[Line<'_>]) -> String {
        lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn renders_tables_aligned_without_raw_markdown_delimiters() {
        let md = "\
| Name | Image | Status |
|---|---|---|
| **commander-llama-swap** | `commander-llama-swap:cuda` | Up 1h |
| **ollama** | `ollama/ollama:latest` | Up 2h |";
        let lines = render(md, 78, &Theme::rusty());
        let txt = flat(&lines);
        assert!(!txt.contains("**"), "raw bold leaked: {txt}");
        assert!(!txt.contains('`'), "raw backticks leaked: {txt}");
        assert!(!txt.contains("|---|"), "raw md separator leaked: {txt}");
        assert!(txt.contains("─┼─"), "expected box separator: {txt}");
        assert!(txt.contains("commander-llama-swap"), "{txt}");
        assert!(txt.contains("ollama/ollama:latest"), "{txt}");
    }

    #[test]
    fn renders_headings_bullets_inline_bold_code_and_fences() {
        let md = "\
## Overview

- **Goal:** Run `llama-server` on RTX 4090
- Watch `*.rs` files without breaking globs

```bash
docker ps
```";
        let lines = render(md, 60, &Theme::classic());
        let txt = flat(&lines);
        assert!(!txt.contains("## "), "heading hashes leaked: {txt}");
        assert!(!txt.contains("**"), "bold markers leaked: {txt}");
        assert!(!txt.contains("```"), "fence markers leaked: {txt}");
        assert!(txt.contains("• Goal: Run llama-server"), "{txt}");
        assert!(txt.contains("*.rs"), "glob must survive intact: {txt}");
        assert!(txt.contains("│ docker ps"), "{txt}");
    }

    #[test]
    fn nested_bold_code_strips_backticks_and_emoji_table_columns_align() {
        let md = "\
1. **`qwen3.6-35b-a3b-think`** is fastest.

| Model | Decode | Prompt | Tool |
|---|---|---|---|
| **`qwen3.6-35b-a3b-think`** ⭐ | **179.7** | **150.9** | **3/3** |
| `qwen3.6-35b-a3b-nothink` | 176.8 | 128.7 | 3/3 |
| `lfm2.5-24b-a2b` | ❌ Error | ❌ Error | 0/3 |";
        let lines = render(md, 90, &Theme::rusty());
        let txt = flat(&lines);
        assert!(!txt.contains('`'), "nested backticks leaked: {txt}");
        assert!(!txt.contains("**"), "raw bold leaked: {txt}");

        // Every table line (header, separator, all 3 body rows) must have identical display width.
        let table_lines: Vec<&Line<'_>> = lines
            .iter()
            .filter(|l| {
                let s: String = l.spans.iter().map(|sp| sp.content.as_ref()).collect();
                s.contains('│') || s.contains('┼')
            })
            .collect();
        assert_eq!(table_lines.len(), 5, "expected header + sep + 3 rows");
        let w0 = table_lines[0].width();
        for (idx, tl) in table_lines.iter().enumerate() {
            assert_eq!(
                tl.width(),
                w0,
                "table row {idx} width {} != header width {w0}: {txt}",
                tl.width()
            );
        }
    }
}
