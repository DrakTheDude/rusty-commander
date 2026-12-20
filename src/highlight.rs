//! Lightweight, zero-dependency IDE-style syntax highlighter for Agent code blocks
//! and file previews.
//!
//! Uses only semantic `Theme::syn_*` roles so highlighting stays crisp and legible in
//! both Rusty (truecolor) and Classic (16-color Norton Commander) skins.

use ratatui::style::Style;
use ratatui::text::{Line, Span};

use crate::theme::Theme;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lang {
    Shell,
    Python,
    Rust,
    JsTs,
    CStyle,
    Json,
    TomlYaml,
    Sql,
    Diff,
    Plain,
}

impl Lang {
    /// Detect language from a Markdown fence tag or file path, falling back to a shebang.
    pub fn detect(hint: Option<&str>, first_line: Option<&str>) -> Self {
        if let Some(raw) = hint {
            let trimmed = raw.trim();
            // Handle full paths or filenames by checking extension first, then raw tag.
            let lower = trimmed.to_ascii_lowercase();
            let key = lower
                .rsplit('/')
                .next()
                .and_then(|name| {
                    if name == "dockerfile" || name == "makefile" {
                        Some(name)
                    } else {
                        name.rsplit_once('.').map(|(_, ext)| ext)
                    }
                })
                .unwrap_or(lower.as_str());

            match key {
                "sh" | "bash" | "zsh" | "shell" | "fish" | "console" | "makefile"
                | "dockerfile" => {
                    return Self::Shell;
                }
                "py" | "python" | "python3" => return Self::Python,
                "rs" | "rust" => return Self::Rust,
                "js" | "jsx" | "ts" | "tsx" | "mjs" | "cjs" | "javascript" | "typescript" => {
                    return Self::JsTs;
                }
                "c" | "h" | "cc" | "cpp" | "cxx" | "hpp" | "go" | "java" | "cs" | "csharp" => {
                    return Self::CStyle;
                }
                "json" | "jsonl" | "jsonc" => return Self::Json,
                "toml" | "yaml" | "yml" | "ini" | "conf" | "cfg" | "service" | "timer" | "env" => {
                    return Self::TomlYaml;
                }
                "sql" => return Self::Sql,
                "diff" | "patch" => return Self::Diff,
                _ => {}
            }
        }

        if let Some(first) = first_line {
            let f = first.trim();
            if let Some(shebang) = f.strip_prefix("#!") {
                let s = shebang.to_ascii_lowercase();
                if s.contains("python") {
                    return Self::Python;
                }
                if s.contains("node") || s.contains("deno") || s.contains("bun") {
                    return Self::JsTs;
                }
                if s.contains("sh") || s.contains("bash") || s.contains("zsh") {
                    return Self::Shell;
                }
            }
        }

        Self::Plain
    }
}

/// Highlight a multi-line code snippet, wrapping each line to `max_w` cells with a gutter prefix.
pub fn render_code_lines(
    code: &str,
    hint: Option<&str>,
    max_w: usize,
    gutter: &str,
    gutter_style: Style,
    base: Style,
    t: &Theme,
) -> Vec<Line<'static>> {
    let first_line = code.lines().next();
    let lang = Lang::detect(hint, first_line);
    render_code_lines_with_lang(code, lang, max_w, gutter, gutter_style, base, t)
}

/// Highlight a multi-line code snippet with an already-detected language.
pub fn render_code_lines_with_lang(
    code: &str,
    lang: Lang,
    max_w: usize,
    gutter: &str,
    gutter_style: Style,
    base: Style,
    t: &Theme,
) -> Vec<Line<'static>> {
    let gutter_w = gutter.chars().count();
    let code_w = max_w.saturating_sub(gutter_w).max(8);

    let mut out = Vec::new();
    for raw_line in code.split('\n') {
        let styled = highlight_line(raw_line, lang, base, t);
        for seg in wrap_code_spans(styled, code_w) {
            let mut spans = Vec::with_capacity(seg.len() + 1);
            spans.push(Span::styled(gutter.to_string(), gutter_style));
            spans.extend(seg);
            out.push(Line::from(spans));
        }
    }
    out
}

/// Highlight a single line of code into styled spans preserving exact whitespace.
pub fn highlight_line(line: &str, lang: Lang, base: Style, t: &Theme) -> Vec<Span<'static>> {
    if line.is_empty() {
        return vec![Span::styled(String::new(), base)];
    }

    let trimmed = line.trim_start();
    // Truncation footer emitted by `format_content_preview`: "… (+21 more lines)".
    if trimmed.starts_with("… (+") && trimmed.ends_with(")") {
        return vec![Span::styled(line.to_string(), t.dim)];
    }
    // Plain text (`text`/`txt` fences, ASCII diagrams): render verbatim without tokenizing numbers or quotes.
    if lang == Lang::Plain {
        return vec![Span::styled(line.to_string(), base)];
    }
    // Unified diff: headers/hunks in type color, additions in ok (green), removals in bad (red).
    if lang == Lang::Diff {
        let style = if line.starts_with("+++") || line.starts_with("---") || line.starts_with("@@")
        {
            base.patch(t.syn_type)
        } else if line.starts_with('+') {
            let mut st = base;
            if let Some(fg) = t.ok.fg {
                st = st.fg(fg);
            }
            st
        } else if line.starts_with('-') {
            let mut st = base;
            if let Some(fg) = t.bad.fg {
                st = st.fg(fg);
            }
            st
        } else {
            base
        };
        return vec![Span::styled(line.to_string(), style)];
    }
    // Shebang line: #!/usr/bin/env bash
    if trimmed.starts_with("#!") {
        return vec![Span::styled(line.to_string(), t.syn_type)];
    }
    // TOML/INI section header: [section]
    if lang == Lang::TomlYaml && trimmed.starts_with('[') && trimmed.ends_with(']') {
        return vec![Span::styled(line.to_string(), t.syn_type)];
    }
    // Rust outer/inner attribute: #[derive(...)]
    if lang == Lang::Rust && (trimmed.starts_with("#[") || trimmed.starts_with("#![")) {
        return vec![Span::styled(line.to_string(), t.syn_type)];
    }
    // Python decorator: @dataclass
    if lang == Lang::Python && trimmed.starts_with('@') {
        return vec![Span::styled(line.to_string(), t.syn_type)];
    }

    let mut spans: Vec<Span<'static>> = Vec::new();
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    // In TOML/YAML, highlight leading key before `:` or `=`.
    if lang == Lang::TomlYaml
        && !trimmed.starts_with('#')
        && !trimmed.starts_with('-')
        && let Some((key_end, _sep)) = find_kv_key(line)
    {
        let leading = line.len() - trimmed.len();
        if leading > 0 {
            push_merged(&mut spans, &line[..leading], base);
        }
        push_merged(&mut spans, &line[leading..key_end], t.syn_var);
        i = key_end;
    }

    while i < len {
        let b = bytes[i];

        // 1. Line comments
        if b == b'#'
            && matches!(
                lang,
                Lang::Shell | Lang::Python | Lang::TomlYaml | Lang::Plain
            )
        {
            // In shell, `#` only starts a comment at start-of-line or after whitespace/`;`.
            let shell_comment = lang != Lang::Shell
                || i == 0
                || bytes[i - 1].is_ascii_whitespace()
                || bytes[i - 1] == b';';
            if shell_comment {
                push_merged(&mut spans, &line[i..], t.syn_comment);
                break;
            }
        }
        if b == b'/'
            && i + 1 < len
            && bytes[i + 1] == b'/'
            && matches!(
                lang,
                Lang::Rust | Lang::JsTs | Lang::CStyle | Lang::Json | Lang::Plain
            )
        {
            push_merged(&mut spans, &line[i..], t.syn_comment);
            break;
        }
        if b == b'-' && i + 1 < len && bytes[i + 1] == b'-' && lang == Lang::Sql {
            push_merged(&mut spans, &line[i..], t.syn_comment);
            break;
        }

        // 2. Quoted strings ("...", '...', `...`)
        if b == b'"' || b == b'\'' || (b == b'`' && matches!(lang, Lang::Shell | Lang::JsTs)) {
            // In Rust, a single quote before an identifier like `'a` or `'static` is a lifetime!
            if b == b'\'' && lang == Lang::Rust && is_rust_lifetime(bytes, i) {
                let mut end = i + 1;
                while end < len && is_ident_continue(bytes[end]) {
                    end += 1;
                }
                push_merged(&mut spans, &line[i..end], t.syn_var);
                i = end;
                continue;
            }

            let end = scan_string(bytes, i, b);
            let slice = &line[i..end];
            if lang == Lang::Json && b == b'"' && followed_by_colon(bytes, end) {
                push_merged(&mut spans, slice, t.syn_var);
            } else if lang == Lang::Shell && b == b'"' {
                highlight_shell_double_string(slice, t, &mut spans);
            } else {
                push_merged(&mut spans, slice, t.syn_string);
            }
            i = end;
            continue;
        }

        // 3. Shell variables ($VAR, ${VAR}, $1, $?)
        if b == b'$' && matches!(lang, Lang::Shell | Lang::Plain) {
            let end = scan_shell_var(bytes, i);
            if end > i + 1 {
                push_merged(&mut spans, &line[i..end], t.syn_var);
                i = end;
                continue;
            }
        }

        // 4. Shell flags (--version, -y, -euo)
        if b == b'-'
            && lang == Lang::Shell
            && (i == 0 || bytes[i - 1].is_ascii_whitespace())
            && i + 1 < len
            && (bytes[i + 1].is_ascii_alphanumeric() || bytes[i + 1] == b'-')
        {
            let mut end = i + 1;
            while end < len
                && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'-' || bytes[end] == b'_')
            {
                end += 1;
            }
            push_merged(&mut spans, &line[i..end], t.syn_type);
            i = end;
            continue;
        }

        // 5. Numbers (0, 42, 3.14, 0x1f)
        if b.is_ascii_digit() && (i == 0 || !is_ident_continue(bytes[i - 1])) {
            let mut end = i + 1;
            while end < len
                && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'.' || bytes[end] == b'_')
            {
                end += 1;
            }
            push_merged(&mut spans, &line[i..end], t.syn_number);
            i = end;
            continue;
        }

        // 6. Identifiers, keywords, types, functions, and shell commands
        if is_ident_start(b) {
            let mut end = i + 1;
            while end < len
                && (is_ident_continue(bytes[end]) || (lang == Lang::Shell && bytes[end] == b'-'))
            {
                end += 1;
            }
            // Rust macros: println!, vec!, format!
            if lang == Lang::Rust && end < len && bytes[end] == b'!' {
                end += 1;
                push_merged(&mut spans, &line[i..end], t.syn_func);
                i = end;
                continue;
            }
            let word = &line[i..end];
            // Shell variable assignment: PYTHON_VERSION=...
            if lang == Lang::Shell && end < len && bytes[end] == b'=' && !word.contains('-') {
                push_merged(&mut spans, word, t.syn_var);
                i = end;
                continue;
            }
            let next_non_ws = bytes[end..]
                .iter()
                .find(|c| !c.is_ascii_whitespace())
                .copied();
            let style = classify_word(word, lang, next_non_ws == Some(b'('), base, t);
            push_merged(&mut spans, word, style);
            i = end;
            continue;
        }

        // 7. Single UTF-8 char fallback (operators, punctuation, whitespace)
        let ch = line[i..].chars().next().unwrap();
        let next = i + ch.len_utf8();
        push_merged(&mut spans, &line[i..next], base);
        i = next;
    }

    if spans.is_empty() {
        spans.push(Span::styled(String::new(), base));
    }
    spans
}

/// Hard-wrap styled code spans to `max_w` cells while preserving exact leading indentation.
pub fn wrap_code_spans(spans: Vec<Span<'static>>, max_w: usize) -> Vec<Vec<Span<'static>>> {
    let max_w = max_w.max(8);
    let mut rows: Vec<Vec<Span<'static>>> = Vec::new();
    let mut cur: Vec<Span<'static>> = Vec::new();
    let mut cur_w = 0usize;

    for span in spans {
        let style = span.style;
        let mut piece = String::new();
        for ch in span.content.chars() {
            if cur_w >= max_w {
                if !piece.is_empty() {
                    push_merged(&mut cur, &piece, style);
                    piece.clear();
                }
                rows.push(std::mem::take(&mut cur));
                cur_w = 0;
            }
            piece.push(ch);
            cur_w += 1;
        }
        if !piece.is_empty() {
            push_merged(&mut cur, &piece, style);
        }
    }

    if !cur.is_empty() || rows.is_empty() {
        rows.push(cur);
    }
    rows
}

fn push_merged(spans: &mut Vec<Span<'static>>, text: &str, style: Style) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = spans.last_mut()
        && last.style == style
    {
        let mut merged = last.content.to_string();
        merged.push_str(text);
        last.content = merged.into();
    } else {
        spans.push(Span::styled(text.to_string(), style));
    }
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_rust_lifetime(bytes: &[u8], quote_idx: usize) -> bool {
    let len = bytes.len();
    if quote_idx + 1 >= len || !is_ident_start(bytes[quote_idx + 1]) {
        return false;
    }
    // Char literal like `'a'` has closing quote right after 1 char; lifetime does not.
    !(quote_idx + 2 < len && bytes[quote_idx + 2] == b'\'')
}

fn scan_string(bytes: &[u8], start: usize, quote: u8) -> usize {
    let len = bytes.len();
    let mut i = start + 1;
    while i < len {
        let b = bytes[i];
        if b == b'\\' && quote != b'\'' && i + 1 < len {
            i += 2;
            continue;
        }
        if b == quote {
            return i + 1;
        }
        i += 1;
    }
    len
}

fn followed_by_colon(bytes: &[u8], mut i: usize) -> bool {
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    i < bytes.len() && bytes[i] == b':'
}

fn scan_shell_var(bytes: &[u8], start: usize) -> usize {
    let len = bytes.len();
    if start + 1 >= len {
        return start + 1;
    }
    if bytes[start + 1] == b'{' {
        let mut i = start + 2;
        while i < len && bytes[i] != b'}' {
            i += 1;
        }
        return if i < len { i + 1 } else { len };
    }
    if matches!(bytes[start + 1], b'?' | b'!' | b'@' | b'*' | b'#' | b'$')
        || bytes[start + 1].is_ascii_digit()
    {
        return start + 2;
    }
    let mut i = start + 1;
    while i < len && is_ident_continue(bytes[i]) {
        i += 1;
    }
    i
}

/// Highlight `$VAR` / `${VAR}` expansions inside double-quoted shell strings.
fn highlight_shell_double_string(slice: &str, t: &Theme, out: &mut Vec<Span<'static>>) {
    let bytes = slice.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut seg_start = 0usize;
    while i < len {
        if bytes[i] == b'\\' && i + 1 < len {
            i += 2;
            continue;
        }
        if bytes[i] == b'$' {
            let end = scan_shell_var(bytes, i);
            if end > i + 1 {
                if i > seg_start {
                    push_merged(out, &slice[seg_start..i], t.syn_string);
                }
                push_merged(out, &slice[i..end], t.syn_var);
                i = end;
                seg_start = end;
                continue;
            }
        }
        i += 1;
    }
    if seg_start < len {
        push_merged(out, &slice[seg_start..], t.syn_string);
    }
}

fn find_kv_key(line: &str) -> Option<(usize, u8)> {
    let bytes = line.as_bytes();
    let start = bytes.iter().position(|b| !b.is_ascii_whitespace())?;
    if !is_ident_start(bytes[start]) && bytes[start] != b'"' {
        return None;
    }
    let mut i = start;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b':' || b == b'=' {
            if i > start {
                return Some((i, b));
            }
            return None;
        }
        if !(b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b' ')) {
            return None;
        }
        i += 1;
    }
    None
}

fn classify_word(word: &str, lang: Lang, is_call: bool, base: Style, t: &Theme) -> Style {
    match lang {
        Lang::Shell => {
            if matches!(
                word,
                "if" | "then"
                    | "else"
                    | "elif"
                    | "fi"
                    | "for"
                    | "in"
                    | "do"
                    | "done"
                    | "while"
                    | "until"
                    | "case"
                    | "esac"
                    | "function"
                    | "return"
                    | "exit"
                    | "break"
                    | "continue"
                    | "export"
                    | "local"
                    | "readonly"
                    | "set"
                    | "unset"
                    | "source"
                    | "trap"
            ) {
                t.syn_keyword
            } else if matches!(
                word,
                "echo"
                    | "printf"
                    | "command"
                    | "sudo"
                    | "apt"
                    | "apt-get"
                    | "dnf"
                    | "yum"
                    | "pacman"
                    | "brew"
                    | "chmod"
                    | "chown"
                    | "mkdir"
                    | "rm"
                    | "cp"
                    | "mv"
                    | "ls"
                    | "cd"
                    | "cat"
                    | "grep"
                    | "sed"
                    | "awk"
                    | "find"
                    | "curl"
                    | "wget"
                    | "tar"
                    | "git"
                    | "docker"
                    | "systemctl"
                    | "journalctl"
                    | "python"
                    | "python3"
                    | "pip"
                    | "pip3"
                    | "cargo"
                    | "rustc"
                    | "test"
                    | "which"
                    | "env"
                    | "sleep"
            ) || is_call
            {
                t.syn_func
            } else if matches!(word, "true" | "false") {
                t.syn_number
            } else {
                base
            }
        }
        Lang::Python => {
            if matches!(
                word,
                "def"
                    | "class"
                    | "if"
                    | "elif"
                    | "else"
                    | "for"
                    | "while"
                    | "in"
                    | "not"
                    | "and"
                    | "or"
                    | "is"
                    | "return"
                    | "yield"
                    | "import"
                    | "from"
                    | "as"
                    | "with"
                    | "try"
                    | "except"
                    | "finally"
                    | "raise"
                    | "pass"
                    | "break"
                    | "continue"
                    | "lambda"
                    | "async"
                    | "await"
                    | "match"
                    | "case"
                    | "global"
                    | "nonlocal"
                    | "assert"
                    | "del"
            ) {
                t.syn_keyword
            } else if matches!(word, "True" | "False" | "None") {
                t.syn_number
            } else if matches!(
                word,
                "int"
                    | "str"
                    | "float"
                    | "bool"
                    | "list"
                    | "dict"
                    | "set"
                    | "tuple"
                    | "bytes"
                    | "Path"
                    | "Exception"
                    | "self"
                    | "cls"
            ) {
                t.syn_type
            } else if is_call {
                t.syn_func
            } else {
                base
            }
        }
        Lang::Rust => {
            if matches!(
                word,
                "fn" | "let"
                    | "mut"
                    | "pub"
                    | "struct"
                    | "enum"
                    | "impl"
                    | "trait"
                    | "type"
                    | "const"
                    | "static"
                    | "mod"
                    | "use"
                    | "crate"
                    | "super"
                    | "if"
                    | "else"
                    | "match"
                    | "for"
                    | "in"
                    | "while"
                    | "loop"
                    | "break"
                    | "continue"
                    | "return"
                    | "where"
                    | "as"
                    | "ref"
                    | "move"
                    | "async"
                    | "await"
                    | "unsafe"
                    | "extern"
                    | "dyn"
            ) {
                t.syn_keyword
            } else if matches!(word, "true" | "false") {
                t.syn_number
            } else if matches!(
                word,
                "bool"
                    | "char"
                    | "str"
                    | "usize"
                    | "isize"
                    | "u8"
                    | "u16"
                    | "u32"
                    | "u64"
                    | "u128"
                    | "i8"
                    | "i16"
                    | "i32"
                    | "i64"
                    | "i128"
                    | "f32"
                    | "f64"
                    | "Self"
                    | "String"
                    | "Vec"
                    | "Option"
                    | "Result"
                    | "Box"
                    | "Arc"
                    | "Path"
                    | "PathBuf"
                    | "Some"
                    | "None"
                    | "Ok"
                    | "Err"
            ) || word.chars().next().is_some_and(|c| c.is_ascii_uppercase())
            {
                t.syn_type
            } else if is_call {
                t.syn_func
            } else {
                base
            }
        }
        Lang::JsTs => {
            if matches!(
                word,
                "const"
                    | "let"
                    | "var"
                    | "function"
                    | "return"
                    | "if"
                    | "else"
                    | "for"
                    | "of"
                    | "in"
                    | "while"
                    | "switch"
                    | "case"
                    | "default"
                    | "break"
                    | "continue"
                    | "try"
                    | "catch"
                    | "finally"
                    | "throw"
                    | "new"
                    | "class"
                    | "extends"
                    | "import"
                    | "export"
                    | "from"
                    | "async"
                    | "await"
                    | "typeof"
                    | "interface"
                    | "type"
                    | "enum"
                    | "implements"
                    | "readonly"
            ) {
                t.syn_keyword
            } else if matches!(word, "true" | "false" | "null" | "undefined") {
                t.syn_number
            } else if matches!(
                word,
                "string" | "number" | "boolean" | "void" | "any" | "unknown"
            ) || word.chars().next().is_some_and(|c| c.is_ascii_uppercase())
            {
                t.syn_type
            } else if is_call {
                t.syn_func
            } else {
                base
            }
        }
        Lang::CStyle => {
            if matches!(
                word,
                "if" | "else"
                    | "for"
                    | "while"
                    | "do"
                    | "switch"
                    | "case"
                    | "default"
                    | "break"
                    | "continue"
                    | "return"
                    | "struct"
                    | "enum"
                    | "union"
                    | "typedef"
                    | "const"
                    | "static"
                    | "extern"
                    | "inline"
                    | "class"
                    | "public"
                    | "private"
                    | "protected"
                    | "namespace"
                    | "template"
                    | "func"
                    | "package"
                    | "import"
                    | "defer"
                    | "go"
                    | "select"
                    | "chan"
                    | "range"
                    | "var"
                    | "type"
                    | "interface"
            ) {
                t.syn_keyword
            } else if matches!(word, "true" | "false" | "NULL" | "nullptr" | "nil" | "null") {
                t.syn_number
            } else if matches!(
                word,
                "void"
                    | "int"
                    | "char"
                    | "long"
                    | "short"
                    | "float"
                    | "double"
                    | "bool"
                    | "size_t"
                    | "uint8_t"
                    | "uint32_t"
                    | "uint64_t"
                    | "int32_t"
                    | "int64_t"
                    | "string"
                    | "error"
                    | "auto"
            ) {
                t.syn_type
            } else if is_call {
                t.syn_func
            } else {
                base
            }
        }
        Lang::Json => {
            if matches!(word, "true" | "false" | "null") {
                t.syn_number
            } else {
                base
            }
        }
        Lang::TomlYaml => {
            if matches!(
                word,
                "true" | "false" | "yes" | "no" | "null" | "on" | "off"
            ) {
                t.syn_number
            } else {
                base
            }
        }
        Lang::Sql => {
            let up = word.to_ascii_uppercase();
            if matches!(
                up.as_str(),
                "SELECT"
                    | "FROM"
                    | "WHERE"
                    | "INSERT"
                    | "INTO"
                    | "VALUES"
                    | "UPDATE"
                    | "SET"
                    | "DELETE"
                    | "CREATE"
                    | "TABLE"
                    | "DROP"
                    | "ALTER"
                    | "JOIN"
                    | "LEFT"
                    | "RIGHT"
                    | "INNER"
                    | "OUTER"
                    | "ON"
                    | "AND"
                    | "OR"
                    | "NOT"
                    | "IN"
                    | "IS"
                    | "AS"
                    | "ORDER"
                    | "BY"
                    | "GROUP"
                    | "HAVING"
                    | "LIMIT"
                    | "OFFSET"
                    | "DISTINCT"
                    | "PRIMARY"
                    | "KEY"
            ) {
                t.syn_keyword
            } else if matches!(up.as_str(), "NULL" | "TRUE" | "FALSE") {
                t.syn_number
            } else if is_call {
                t.syn_func
            } else {
                base
            }
        }
        Lang::Diff => base,
        Lang::Plain => {
            if is_call {
                t.syn_func
            } else if matches!(word, "true" | "false" | "null") {
                t.syn_number
            } else {
                base
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_language_from_extension_tag_and_shebang() {
        assert_eq!(Lang::detect(Some("check_python.sh"), None), Lang::Shell);
        assert_eq!(Lang::detect(Some("bash"), None), Lang::Shell);
        assert_eq!(Lang::detect(Some("app.py"), None), Lang::Python);
        assert_eq!(Lang::detect(Some("src/main.rs"), None), Lang::Rust);
        assert_eq!(Lang::detect(Some("config.toml"), None), Lang::TomlYaml);
        assert_eq!(Lang::detect(Some("data.json"), None), Lang::Json);
        assert_eq!(
            Lang::detect(None, Some("#!/usr/bin/env python3")),
            Lang::Python
        );
        assert_eq!(Lang::detect(None, Some("#!/bin/bash")), Lang::Shell);
    }

    #[test]
    fn highlights_bash_keywords_strings_vars_comments_and_flags() {
        let t = Theme::rusty();
        let spans = highlight_line(
            r#"if command -v python3; then echo "Found: $PYTHON_VERSION"; fi # ok"#,
            Lang::Shell,
            t.panel,
            &t,
        );
        assert!(
            spans
                .iter()
                .any(|s| s.content == "if" && s.style == t.syn_keyword)
        );
        assert!(
            spans
                .iter()
                .any(|s| s.content == "command" && s.style == t.syn_func)
        );
        assert!(
            spans
                .iter()
                .any(|s| s.content == "-v" && s.style == t.syn_type)
        );
        assert!(
            spans
                .iter()
                .any(|s| s.content == "$PYTHON_VERSION" && s.style == t.syn_var)
        );
        assert!(
            spans
                .iter()
                .any(|s| s.content.contains("Found:") && s.style == t.syn_string)
        );
        assert!(
            spans
                .iter()
                .any(|s| s.content == "# ok" && s.style == t.syn_comment)
        );
    }

    #[test]
    fn highlights_rust_and_json_and_preserves_indentation_when_wrapping() {
        let t = Theme::classic();
        let rs = highlight_line(
            "    pub fn demo<'a>(n: usize) -> Result<()> { println!(\"{n}\"); }",
            Lang::Rust,
            t.panel,
            &t,
        );
        assert!(
            rs.iter()
                .any(|s| s.content == "pub" && s.style == t.syn_keyword)
        );
        assert!(rs.iter().any(|s| s.content == "'a" && s.style == t.syn_var));
        assert!(
            rs.iter()
                .any(|s| s.content == "usize" && s.style == t.syn_type)
        );
        assert!(
            rs.iter()
                .any(|s| s.content == "println!" && s.style == t.syn_func)
        );

        let wrapped = wrap_code_spans(rs, 20);
        assert!(wrapped.len() >= 3);
        assert!(
            wrapped[0][0].content.starts_with("    "),
            "leading indent must be preserved"
        );

        let js = highlight_line(r#"  "verified": true"#, Lang::Json, t.panel, &t);
        assert!(
            js.iter()
                .any(|s| s.content == "\"verified\"" && s.style == t.syn_var)
        );
        assert!(
            js.iter()
                .any(|s| s.content == "true" && s.style == t.syn_number)
        );
    }

    #[test]
    fn highlights_unified_diff_lines_with_semantic_colors() {
        assert_eq!(Lang::detect(Some("diff"), None), Lang::Diff);
        assert_eq!(Lang::detect(Some("fix.patch"), None), Lang::Diff);
        let t = Theme::rusty();

        let hdr = highlight_line("@@ -2,1 +2,1 @@", Lang::Diff, t.panel, &t);
        assert_eq!(hdr[0].style.fg, t.syn_type.fg);

        let rem = highlight_line("-old_value = 1", Lang::Diff, t.panel, &t);
        assert_eq!(rem[0].style.fg, t.bad.fg);

        let add = highlight_line("+new_value = 2", Lang::Diff, t.panel, &t);
        assert_eq!(add[0].style.fg, t.ok.fg);

        let ctx = highlight_line(" unchanged = true", Lang::Diff, t.panel, &t);
        assert_eq!(ctx[0].style, t.panel);
    }
}
