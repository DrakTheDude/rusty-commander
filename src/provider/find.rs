//! Search: recursive filename and content search (literal, glob, regex, whole-word)
//! run as a streaming background job with live panel updates, per-match / per-file grouping,
//! and syntax-highlighted F9 Detail context previews.
//!
//! Rules: symlinks are listed but never followed (no loops), content files are opened with
//! `O_NOFOLLOW | O_NONBLOCK` + `is_file()` checks (never blocks on FIFOs/devices), the walk stays
//! on the starting filesystem like `find -xdev`, binary files are auto-skipped via NUL probe,
//! and leaving the panel stops the walk immediately (`Drop`).

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use anyhow::{Result, bail};
use ratatui::layout::Constraint;

use super::files::fmt_time;
use super::{
    ActionCtx, ActionDef, Column, Item, ItemKind, JobSpec, LISTING_CAP, Nav, Outcome, Provider,
    Source, human_size, sanitize,
};
use crate::jobs::{JobCtx, JobEnd};

/// Max matches recorded per single file so one giant/minified file cannot drown out everything else.
const MAX_HITS_PER_FILE: usize = 200;

/// Directories skipped when `skip_noise` is enabled.
const NOISE_DIRS: [&str; 8] = [
    ".git",
    "target",
    "node_modules",
    ".venv",
    "__pycache__",
    "dist",
    "build",
    ".cache",
];

/// Preset max file sizes offered in the Search options dialog.
pub const MAX_SIZE_PRESETS: [(u64, &str); 4] = [
    (512 * 1024, "512 KiB"),
    (2 * 1024 * 1024, "2 MiB"),
    (8 * 1024 * 1024, "8 MiB"),
    (32 * 1024 * 1024, "32 MiB"),
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SearchMode {
    #[default]
    Both,
    Content,
    Name,
}

impl SearchMode {
    pub const ALL: [SearchMode; 3] = [SearchMode::Both, SearchMode::Content, SearchMode::Name];

    pub fn label(self) -> &'static str {
        match self {
            SearchMode::Both => "Name + Content",
            SearchMode::Content => "Content (grep)",
            SearchMode::Name => "Filename only",
        }
    }

    pub fn short(self) -> &'static str {
        match self {
            SearchMode::Both => "name+content",
            SearchMode::Content => "content",
            SearchMode::Name => "name",
        }
    }

    pub fn step(self, delta: isize) -> Self {
        let pos = Self::ALL.iter().position(|&m| m == self).unwrap_or(0) as isize;
        let next = (pos + delta).rem_euclid(Self::ALL.len() as isize) as usize;
        Self::ALL[next]
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SearchGroup {
    #[default]
    Matches,
    Files,
}

impl SearchGroup {
    pub fn toggle(self) -> Self {
        match self {
            SearchGroup::Matches => SearchGroup::Files,
            SearchGroup::Files => SearchGroup::Matches,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchSpec {
    pub root: PathBuf,
    pub query: String,
    pub mode: SearchMode,
    /// Optional comma/space-separated filename globs (e.g. `*.rs, *.toml`).
    pub file_glob: String,
    pub regex: bool,
    pub case_sensitive: bool,
    pub whole_word: bool,
    pub include_hidden: bool,
    pub skip_noise: bool,
    pub max_file_bytes: u64,
}

impl SearchSpec {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            query: String::new(),
            mode: SearchMode::Both,
            file_glob: String::new(),
            regex: false,
            case_sensitive: false,
            whole_word: false,
            include_hidden: false,
            skip_noise: true,
            max_file_bytes: 2 * 1024 * 1024,
        }
    }

    pub fn max_size_label(&self) -> &'static str {
        MAX_SIZE_PRESETS
            .iter()
            .find(|(b, _)| *b == self.max_file_bytes)
            .map_or("2 MiB", |(_, l)| *l)
    }

    pub fn step_max_size(&mut self, delta: isize) {
        let pos = MAX_SIZE_PRESETS
            .iter()
            .position(|(b, _)| *b == self.max_file_bytes)
            .unwrap_or(1) as isize;
        let next = (pos + delta).rem_euclid(MAX_SIZE_PRESETS.len() as isize) as usize;
        self.max_file_bytes = MAX_SIZE_PRESETS[next].0;
    }

    /// Compact summary of active non-default flags for panel headers and Detail panes.
    pub fn flags_summary(&self) -> String {
        let mut parts = vec![self.mode.short().to_string()];
        if !self.file_glob.trim().is_empty() {
            parts.push(sanitize(self.file_glob.trim()));
        }
        if self.regex {
            parts.push("regex".into());
        }
        if self.case_sensitive {
            parts.push("Aa".into());
        }
        if self.whole_word {
            parts.push("word".into());
        }
        if self.include_hidden {
            parts.push("hidden".into());
        }
        parts.join(" · ")
    }
}

/// Selected hit location passed to `F3 View`, `F4 Edit`, and `Ctrl+A` Agent handoff.
#[derive(Clone, Debug)]
pub struct SearchLocation {
    pub path: PathBuf,
    pub line: Option<usize>,
    pub query: String,
    pub regex: bool,
    pub case_sensitive: bool,
    pub whole_word: bool,
}

/// One preview line for the `F9 Detail` pane.
#[derive(Clone, Debug)]
pub struct PreviewLine {
    pub line_no: usize,
    pub text: String,
    pub is_match: bool,
    pub spans: Vec<(usize, usize)>,
}

/// Rich `F9 Detail` payload rendered by `ui::draw_search_details`.
#[derive(Clone, Debug)]
pub struct SearchDetailView {
    pub title: String,
    pub meta: Vec<(String, String)>,
    pub preview_heading: String,
    pub preview: Vec<PreviewLine>,
    pub lang_hint: String,
    pub note: Option<String>,
}

/// Compiled matcher supporting literal substring, `*`/`?` glob (name), `regex-lite`, and whole-word.
#[derive(Clone)]
pub struct Matcher {
    raw: String,
    lower: String,
    case_sensitive: bool,
    regex: Option<regex_lite::Regex>,
    is_glob: bool,
}

impl Matcher {
    pub fn compile(
        query: &str,
        regex: bool,
        case_sensitive: bool,
        whole_word: bool,
    ) -> Result<Self> {
        let raw = query.to_string();
        if raw.is_empty() {
            bail!("search query cannot be empty");
        }
        let compiled_re = if regex || whole_word {
            let pat = if regex && whole_word {
                format!(r"\b(?:{raw})\b")
            } else if regex {
                raw.clone()
            } else {
                format!(r"\b{}\b", regex_lite::escape(&raw))
            };
            let re = regex_lite::RegexBuilder::new(&pat)
                .case_insensitive(!case_sensitive)
                .build()
                .map_err(|e| anyhow::anyhow!("invalid regex: {e}"))?;
            Some(re)
        } else {
            None
        };
        let is_glob = compiled_re.is_none() && raw.contains(['*', '?']);
        Ok(Self {
            lower: raw.to_lowercase(),
            raw,
            case_sensitive,
            regex: compiled_re,
            is_glob,
        })
    }

    /// Match a filename (supports `*`/`?` glob when regex & whole_word are off).
    pub fn matches_name(&self, name: &str) -> bool {
        if let Some(re) = &self.regex {
            return re.is_match(name);
        }
        if self.is_glob {
            return if self.case_sensitive {
                glob(
                    &self.raw.chars().collect::<Vec<_>>(),
                    &name.chars().collect::<Vec<_>>(),
                )
            } else {
                glob(
                    &self.lower.chars().collect::<Vec<_>>(),
                    &name.to_lowercase().chars().collect::<Vec<_>>(),
                )
            };
        }
        self.find_span(name).is_some()
    }

    /// Find the byte range `(start, end)` of the first match in `text`.
    pub fn find_span(&self, text: &str) -> Option<(usize, usize)> {
        if let Some(re) = &self.regex {
            return re.find(text).map(|m| (m.start(), m.end()));
        }
        if self.case_sensitive {
            text.find(&self.raw).map(|s| (s, s + self.raw.len()))
        } else {
            find_ascii_or_unicode_icase(text, &self.lower)
        }
    }

    /// Find all non-overlapping byte ranges matching inside `text` (for syntax/match highlighting).
    pub fn find_all_spans(&self, text: &str) -> Vec<(usize, usize)> {
        if let Some(re) = &self.regex {
            return re
                .find_iter(text)
                .filter(|m| m.end() > m.start())
                .map(|m| (m.start(), m.end()))
                .collect();
        }
        let mut out = Vec::new();
        let mut offset = 0;
        while offset < text.len() {
            let slice = &text[offset..];
            let Some((s, e)) = self.find_span(slice) else {
                break;
            };
            if e <= s {
                break;
            }
            out.push((offset + s, offset + e));
            offset += e;
        }
        out
    }
}

/// Case-insensitive substring search returning a valid byte span in `haystack`.
fn find_ascii_or_unicode_icase(haystack: &str, needle_lower: &str) -> Option<(usize, usize)> {
    if needle_lower.is_empty() {
        return None;
    }
    // Fast ASCII path when both strings are ASCII (covers >99% of source/config/log lines).
    if haystack.is_ascii() && needle_lower.is_ascii() {
        let hb = haystack.as_bytes();
        let nb = needle_lower.as_bytes();
        if nb.len() > hb.len() {
            return None;
        }
        for i in 0..=(hb.len() - nb.len()) {
            if hb[i..i + nb.len()]
                .iter()
                .zip(nb.iter())
                .all(|(&a, &b)| a.to_ascii_lowercase() == b)
            {
                return Some((i, i + nb.len()));
            }
        }
        return None;
    }
    // Unicode fallback: map char indices cleanly to byte indices.
    let hay_chars: Vec<(usize, char)> = haystack.char_indices().collect();
    let needle_chars: Vec<char> = needle_lower.chars().collect();
    if needle_chars.len() > hay_chars.len() {
        return None;
    }
    for i in 0..=(hay_chars.len() - needle_chars.len()) {
        let mut ok = true;
        for (j, &nc) in needle_chars.iter().enumerate() {
            let hc = hay_chars[i + j].1;
            let mut lc = hc.to_lowercase();
            if lc.next() != Some(nc) || lc.next().is_some() {
                ok = false;
                break;
            }
        }
        if ok {
            let start = hay_chars[i].0;
            let end_idx = i + needle_chars.len();
            let end = hay_chars
                .get(end_idx)
                .map_or(haystack.len(), |(b, _)| *b);
            return Some((start, end));
        }
    }
    None
}

/// Name matching: `*` and `?` make it a glob over the whole name; otherwise a substring.
/// Both ignore case, like the F10 filter.
pub fn name_matches(pattern: &str, name: &str) -> bool {
    let (p, n) = (pattern.to_lowercase(), name.to_lowercase());
    if p.contains(['*', '?']) {
        glob(
            &p.chars().collect::<Vec<_>>(),
            &n.chars().collect::<Vec<_>>(),
        )
    } else {
        n.contains(&p)
    }
}

/// Parse optional comma/space-separated file filter globs (`*.rs, *.toml`).
fn parse_file_globs(raw: &str) -> Vec<String> {
    raw.split([',', ' ', ';'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn matches_file_filter(globs: &[String], file_name: &str) -> bool {
    if globs.is_empty() {
        return true;
    }
    globs.iter().any(|g| name_matches(g, file_name))
}

/// Iterative wildcard match with one backtrack point: linear in practice, no recursion.
fn glob(p: &[char], n: &[char]) -> bool {
    let (mut pi, mut ni) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while ni < n.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == n[ni]) {
            pi += 1;
            ni += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some((pi, ni));
            pi += 1;
        } else if let Some((sp, sn)) = star {
            pi = sp + 1;
            ni = sn + 1;
            star = Some((sp, sn + 1));
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|c| *c == '*')
}

#[derive(Clone, Debug)]
pub struct Hit {
    pub path: PathBuf,
    pub is_dir: bool,
    pub is_link: bool,
    pub size: u64,
    pub mtime: Option<SystemTime>,
    /// `None` for a filename hit; `Some(1-based line)` for a content hit.
    pub line: Option<usize>,
    /// 1-based character column of the first match on `line`.
    pub col: Option<usize>,
    /// Sanitized snippet of the matched line (bounded for table display).
    pub snippet: Option<String>,
}

#[derive(Clone, Debug)]
struct FileGroup {
    path: PathBuf,
    is_dir: bool,
    is_link: bool,
    size: u64,
    hit_indices: Vec<usize>,
}

#[derive(Default)]
pub struct FindShared {
    hits: Mutex<Vec<Hit>>,
    dirs: AtomicU64,
    files_scanned: AtomicU64,
    unreadable: AtomicU64,
    done: AtomicBool,
    /// Set when the panel goes away: the walk stops at the next entry.
    stop: AtomicBool,
    /// Reached LISTING_CAP hits.
    cut: AtomicBool,
}

/// Sets `done` however the walk ends: finished, cancelled, failed or panicked.
struct DoneOnDrop(Arc<FindShared>);
impl Drop for DoneOnDrop {
    fn drop(&mut self) {
        self.0.done.store(true, Ordering::Relaxed);
    }
}

/// Read up to `max_bytes` from a regular non-symlink file without blocking on FIFOs/devices.
/// Returns `Ok(None)` for non-regular files, oversized files, or binary files (NUL in first 4 KiB).
fn read_text_bounded(path: &Path, max_bytes: u64) -> Result<Option<String>> {
    let f = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = f.metadata()?;
    if !meta.file_type().is_file() || meta.len() > max_bytes {
        return Ok(None);
    }
    let mut buf = Vec::with_capacity(meta.len().min(64 * 1024) as usize);
    f.take(max_bytes + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > max_bytes {
        return Ok(None);
    }
    let probe = buf.len().min(4096);
    if buf[..probe].contains(&0) {
        return Ok(None);
    }
    Ok(Some(String::from_utf8_lossy(&buf).into_owned()))
}

fn compact_snippet(line: &str) -> String {
    let trimmed = line.trim();
    let clean = sanitize(&trimmed.replace('\t', "  "));
    let mut out = String::new();
    for (i, ch) in clean.chars().enumerate() {
        if i >= 160 {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

/// Backwards-compatible filename walk helper (used by unit tests and simple callers).
#[allow(dead_code)]
pub fn walk(root: &Path, pattern: &str, shared: &FindShared, ctx: &JobCtx) -> Result<usize> {
    let mut spec = SearchSpec::new(root.to_path_buf());
    spec.query = pattern.to_string();
    spec.mode = SearchMode::Name;
    spec.include_hidden = true;
    spec.skip_noise = false;
    walk_spec(&spec, shared, ctx)
}

/// Full recursive filename/content walk driven by `SearchSpec`. Returns total hit count.
pub fn walk_spec(spec: &SearchSpec, shared: &FindShared, ctx: &JobCtx) -> Result<usize> {
    let matcher = Matcher::compile(
        &spec.query,
        spec.regex,
        spec.case_sensitive,
        spec.whole_word,
    )?;
    let file_globs = parse_file_globs(&spec.file_glob);
    let dev = fs::metadata(&spec.root)?.dev();
    let mut stack = vec![spec.root.clone()];

    while let Some(dir) = stack.pop() {
        if shared.stop.load(Ordering::Relaxed) {
            bail!("stopped: the search panel was closed");
        }
        ctx.check()?;
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => {
                shared.unreadable.fetch_add(1, Ordering::Relaxed);
                continue;
            }
        };
        let n = shared.dirs.fetch_add(1, Ordering::Relaxed) + 1;
        if n.is_multiple_of(32) {
            ctx.progress(n, None);
        }
        let mut subdirs = Vec::new();
        let mut entries: Vec<_> = entries.flatten().collect();
        entries.sort_by_key(|e| e.file_name());

        for entry in entries {
            if shared.stop.load(Ordering::Relaxed) {
                bail!("stopped: the search panel was closed");
            }
            let path = entry.path();
            let file_name = entry.file_name().to_string_lossy().into_owned();
            let is_hidden = file_name.starts_with('.');

            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            let ft = meta.file_type();

            if ft.is_dir() {
                if spec.skip_noise && NOISE_DIRS.contains(&file_name.as_str()) {
                    continue;
                }
                if !spec.include_hidden && is_hidden {
                    continue;
                }
                if meta.dev() == dev {
                    subdirs.push(path.clone());
                }
                if matches!(spec.mode, SearchMode::Name | SearchMode::Both)
                    && file_globs.is_empty()
                    && matcher.matches_name(&file_name)
                {
                    let mut hits = shared.hits.lock().unwrap_or_else(|e| e.into_inner());
                    if hits.len() >= LISTING_CAP {
                        shared.cut.store(true, Ordering::Relaxed);
                        return Ok(hits.len());
                    }
                    hits.push(Hit {
                        path,
                        is_dir: true,
                        is_link: false,
                        size: meta.len(),
                        mtime: meta.modified().ok(),
                        line: None,
                        col: None,
                        snippet: None,
                    });
                }
                continue;
            }

            if !spec.include_hidden && is_hidden {
                continue;
            }
            if !matches_file_filter(&file_globs, &file_name) {
                continue;
            }

            // Filename match in Name or Both mode.
            if matches!(spec.mode, SearchMode::Name | SearchMode::Both)
                && matcher.matches_name(&file_name)
            {
                let mut hits = shared.hits.lock().unwrap_or_else(|e| e.into_inner());
                if hits.len() >= LISTING_CAP {
                    shared.cut.store(true, Ordering::Relaxed);
                    return Ok(hits.len());
                }
                hits.push(Hit {
                    path: path.clone(),
                    is_dir: false,
                    is_link: ft.is_symlink(),
                    size: meta.len(),
                    mtime: meta.modified().ok(),
                    line: None,
                    col: None,
                    snippet: None,
                });
            }

            // Content match in Content or Both mode (regular non-symlink files only).
            if matches!(spec.mode, SearchMode::Content | SearchMode::Both)
                && ft.is_file()
                && !ft.is_symlink()
                && meta.len() <= spec.max_file_bytes
            {
                shared.files_scanned.fetch_add(1, Ordering::Relaxed);
                let text = match read_text_bounded(&path, spec.max_file_bytes) {
                    Ok(Some(t)) => t,
                    Ok(None) => continue,
                    Err(_) => {
                        shared.unreadable.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                };
                let mut file_hits = Vec::new();
                for (idx, raw_line) in text.split('\n').enumerate() {
                    let line_str = raw_line.trim_end_matches('\r');
                    if let Some((start, _)) = matcher.find_span(line_str) {
                        let col = line_str[..start].chars().count() + 1;
                        file_hits.push(Hit {
                            path: path.clone(),
                            is_dir: false,
                            is_link: false,
                            size: meta.len(),
                            mtime: meta.modified().ok(),
                            line: Some(idx + 1),
                            col: Some(col),
                            snippet: Some(compact_snippet(line_str)),
                        });
                        if file_hits.len() >= MAX_HITS_PER_FILE {
                            break;
                        }
                    }
                }
                if !file_hits.is_empty() {
                    let mut hits = shared.hits.lock().unwrap_or_else(|e| e.into_inner());
                    for h in file_hits {
                        if hits.len() >= LISTING_CAP {
                            shared.cut.store(true, Ordering::Relaxed);
                            return Ok(hits.len());
                        }
                        hits.push(h);
                    }
                }
            }
        }
        subdirs.sort();
        stack.extend(subdirs.into_iter().rev());
    }
    Ok(shared.hits.lock().map_or(0, |h| h.len()))
}

#[derive(Clone, Copy, Debug)]
enum RowRef {
    Header,
    Hit(usize),
    Group(usize),
}

fn header_item(key: &str, title: String) -> Item {
    Item {
        key: format!("hdr:{key}"),
        name: format!("░▒▓ {title} ▓▒░"),
        cols: vec![String::new(), String::new()],
        kind: ItemKind::Header,
    }
}

pub struct FindProvider {
    spec: SearchSpec,
    matcher: Option<Matcher>,
    group: SearchGroup,
    shared: Arc<FindShared>,
    hits: Vec<Hit>,
    groups: Vec<FileGroup>,
    items: Vec<Item>,
    row_map: Vec<RowRef>,
    editor: String,
}

impl FindProvider {
    /// Empty Search panel (when switched to via `F2 → Search` before running a query).
    pub fn empty(root: PathBuf) -> Self {
        let shared = Arc::new(FindShared::default());
        shared.done.store(true, Ordering::Relaxed);
        Self {
            spec: SearchSpec::new(root),
            matcher: None,
            group: SearchGroup::Matches,
            shared,
            hits: Vec::new(),
            groups: Vec::new(),
            items: Vec::new(),
            row_map: Vec::new(),
            editor: super::default_editor(),
        }
    }

    /// Backwards-compatible simple filename search launcher.
    #[allow(dead_code)]
    pub fn start(root: PathBuf, pattern: String) -> Result<(Self, JobSpec)> {
        let mut spec = SearchSpec::new(root);
        spec.query = pattern;
        spec.mode = SearchMode::Name;
        Self::start_spec(spec)
    }

    /// Full-featured Search panel + background job from a `SearchSpec`.
    pub fn start_spec(mut spec: SearchSpec) -> Result<(Self, JobSpec)> {
        spec.query = spec.query.trim().to_string();
        if spec.query.is_empty() {
            bail!("search for what? enter text, a filename pattern, or a regex");
        }
        if !spec.root.is_dir() {
            bail!("{} is not a folder", spec.root.display());
        }
        // Validate regex upfront before spawning the background job so invalid regex stays in the dialog.
        let matcher = Matcher::compile(
            &spec.query,
            spec.regex,
            spec.case_sensitive,
            spec.whole_word,
        )?;
        let shared = Arc::new(FindShared::default());
        let label = format!(
            "Search \"{}\" ({}) in {}",
            sanitize(&spec.query),
            spec.mode.short(),
            sanitize(&spec.root.display().to_string())
        );
        let job = {
            let (shared, spec_clone) = (shared.clone(), spec.clone());
            JobSpec::new(label, None, move |ctx| {
                let _done = DoneOnDrop(shared.clone());
                let n = walk_spec(&spec_clone, &shared, ctx)?;
                let dirs = shared.dirs.load(Ordering::Relaxed);
                let files = shared.files_scanned.load(Ordering::Relaxed);
                let mut msg = if files > 0 {
                    format!(
                        "Search \"{}\": {n} found across {files} files in {dirs} folders",
                        sanitize(&spec_clone.query)
                    )
                } else {
                    format!(
                        "Search \"{}\": {n} found in {dirs} folders",
                        sanitize(&spec_clone.query)
                    )
                };
                let bad = shared.unreadable.load(Ordering::Relaxed);
                if bad > 0 {
                    msg.push_str(&format!(", {bad} unreadable"));
                }
                if shared.cut.load(Ordering::Relaxed) {
                    msg.push_str(&format!(" (stopped at {LISTING_CAP})"));
                }
                Ok(JobEnd::Done(msg))
            })
        };
        let p = Self {
            spec,
            matcher: Some(matcher),
            group: SearchGroup::Matches,
            shared,
            hits: Vec::new(),
            groups: Vec::new(),
            items: Vec::new(),
            row_map: Vec::new(),
            editor: super::default_editor(),
        };
        Ok((p, job))
    }

    fn selected_hit(&self, idx: usize) -> Result<&Hit> {
        match self.row_map.get(idx).copied() {
            Some(RowRef::Hit(hi)) => self
                .hits
                .get(hi)
                .ok_or_else(|| anyhow::anyhow!("nothing selected")),
            Some(RowRef::Group(gi)) => self
                .groups
                .get(gi)
                .and_then(|g| g.hit_indices.first())
                .and_then(|&hi| self.hits.get(hi))
                .ok_or_else(|| anyhow::anyhow!("nothing selected")),
            Some(RowRef::Header) | None => bail!("nothing selected"),
        }
    }

    fn selected_group(&self, idx: usize) -> Option<&FileGroup> {
        match self.row_map.get(idx).copied() {
            Some(RowRef::Group(gi)) => self.groups.get(gi),
            _ => None,
        }
    }

    fn has_content_hits(&self) -> bool {
        self.hits.iter().any(|h| h.line.is_some())
    }

    fn is_name_only_table(&self) -> bool {
        self.group == SearchGroup::Matches
            && (self.spec.mode == SearchMode::Name
                || (!self.hits.is_empty() && !self.has_content_hits()))
    }

    fn relative(&self, p: &Path) -> String {
        let rel = p.strip_prefix(&self.spec.root).unwrap_or(p);
        sanitize(&rel.display().to_string())
    }

    fn push_match_row(&mut self, i: usize) {
        let h = &self.hits[i];
        let mut name = self.relative(&h.path);
        if h.is_dir {
            name.push('/');
        }
        let line_col = match h.line {
            Some(ln) => ln.to_string(),
            None if h.is_dir => "dir".into(),
            None => "file".into(),
        };
        let match_col = match &h.snippet {
            Some(s) => s.clone(),
            None if h.is_dir => "folder".into(),
            None => {
                let (date, _) = fmt_time(h.mtime);
                format!("{} · {date}", crate::jobs::human_bytes(h.size))
            }
        };
        let key = match h.line {
            Some(ln) => format!("{}:{ln}:{i}", h.path.display()),
            None => format!("{}:name:{i}", h.path.display()),
        };
        self.items.push(Item {
            key,
            name,
            cols: vec![line_col, match_col],
            kind: if h.is_dir {
                ItemKind::Dir
            } else if h.is_link {
                ItemKind::Link
            } else if h.line.is_some() {
                ItemKind::File
            } else {
                ItemKind::Ok
            },
        });
        self.row_map.push(RowRef::Hit(i));
    }

    fn push_group_row(&mut self, gi: usize) {
        let g = &self.groups[gi];
        let mut name = self.relative(&g.path);
        if g.is_dir {
            name.push('/');
        }
        let content_count = g
            .hit_indices
            .iter()
            .filter(|&&hi| self.hits[hi].line.is_some())
            .count();
        let count_col = if content_count > 0 {
            content_count.to_string()
        } else if g.is_dir {
            "dir".into()
        } else {
            "name".into()
        };
        let preview = g
            .hit_indices
            .iter()
            .find_map(|&hi| {
                let h = &self.hits[hi];
                Some(format!("L{}: {}", h.line?, h.snippet.as_deref()?))
            })
            .unwrap_or_else(|| {
                if g.is_dir {
                    "folder match".into()
                } else {
                    format!("filename ({})", crate::jobs::human_bytes(g.size))
                }
            });
        self.items.push(Item {
            key: g.path.display().to_string(),
            name,
            cols: vec![count_col, preview],
            kind: if g.is_dir {
                ItemKind::Dir
            } else if g.is_link {
                ItemKind::Link
            } else {
                ItemKind::File
            },
        });
        self.row_map.push(RowRef::Group(gi));
    }

    fn rebuild_items(&mut self) {
        self.items.clear();
        self.groups.clear();
        self.row_map.clear();

        if self.is_name_only_table() {
            for (i, h) in self.hits.iter().enumerate() {
                let (date, _) = fmt_time(h.mtime);
                let mut name = self.relative(&h.path);
                if h.is_dir {
                    name.push('/');
                }
                self.items.push(Item {
                    key: h.path.display().to_string(),
                    name,
                    cols: vec![
                        if h.is_dir {
                            "folder".into()
                        } else {
                            human_size(h.size)
                        },
                        date,
                    ],
                    kind: if h.is_dir {
                        ItemKind::Dir
                    } else if h.is_link {
                        ItemKind::Link
                    } else {
                        ItemKind::File
                    },
                });
                self.row_map.push(RowRef::Hit(i));
            }
            return;
        }

        match self.group {
            SearchGroup::Matches => {
                // Stack filename hits on top and content hits below as results stream in.
                let mut name_idxs = Vec::new();
                let mut content_idxs = Vec::new();
                for (i, h) in self.hits.iter().enumerate() {
                    if h.line.is_none() {
                        name_idxs.push(i);
                    } else {
                        content_idxs.push(i);
                    }
                }
                let both = !name_idxs.is_empty() && !content_idxs.is_empty();
                if both {
                    self.items
                        .push(header_item("files", format!("Files ({})", name_idxs.len())));
                    self.row_map.push(RowRef::Header);
                }
                for i in name_idxs {
                    self.push_match_row(i);
                }
                if both {
                    self.items.push(header_item(
                        "content",
                        format!("Content ({})", content_idxs.len()),
                    ));
                    self.row_map.push(RowRef::Header);
                }
                for i in content_idxs {
                    self.push_match_row(i);
                }
            }
            SearchGroup::Files => {
                let mut by_path: BTreeMap<PathBuf, usize> = BTreeMap::new();
                for (i, h) in self.hits.iter().enumerate() {
                    if let Some(&gi) = by_path.get(&h.path) {
                        self.groups[gi].hit_indices.push(i);
                    } else {
                        let gi = self.groups.len();
                        by_path.insert(h.path.clone(), gi);
                        self.groups.push(FileGroup {
                            path: h.path.clone(),
                            is_dir: h.is_dir,
                            is_link: h.is_link,
                            size: h.size,
                            hit_indices: vec![i],
                        });
                    }
                }
                let mut name_groups = Vec::new();
                let mut content_groups = Vec::new();
                for (gi, g) in self.groups.iter().enumerate() {
                    let has_name = g.hit_indices.iter().any(|&hi| self.hits[hi].line.is_none());
                    if has_name {
                        name_groups.push(gi);
                    } else {
                        content_groups.push(gi);
                    }
                }
                let both = !name_groups.is_empty() && !content_groups.is_empty();
                if both {
                    self.items
                        .push(header_item("files", format!("Files ({})", name_groups.len())));
                    self.row_map.push(RowRef::Header);
                }
                for gi in name_groups {
                    self.push_group_row(gi);
                }
                if both {
                    self.items.push(header_item(
                        "content",
                        format!("Content ({})", content_groups.len()),
                    ));
                    self.row_map.push(RowRef::Header);
                }
                for gi in content_groups {
                    self.push_group_row(gi);
                }
            }
        }
    }

    fn build_context_preview(&self, hit: &Hit, context_radius: usize) -> (Vec<PreviewLine>, Option<String>) {
        if hit.is_dir {
            return (Vec::new(), Some("Directory match — Enter opens in Files".into()));
        }
        let Ok(f) = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&hit.path)
        else {
            return (Vec::new(), Some("File could not be opened for preview".into()));
        };
        let Ok(meta) = f.metadata() else {
            return (Vec::new(), None);
        };
        if !meta.file_type().is_file() {
            return (Vec::new(), Some("Not a regular file".into()));
        }
        // Bounded read up to 4 MiB so even large log hits preview cleanly without OOM.
        const PREVIEW_CAP: u64 = 4 * 1024 * 1024;
        let mut buf = Vec::new();
        if f.take(PREVIEW_CAP).read_to_end(&mut buf).is_err() {
            return (Vec::new(), Some("Read error during preview".into()));
        }
        if buf[..buf.len().min(4096)].contains(&0) {
            return (Vec::new(), Some("Binary file (press F3 for hex view)".into()));
        }
        let text = String::from_utf8_lossy(&buf);
        let lines: Vec<&str> = text.split('\n').collect();
        let target = hit.line.unwrap_or(1).saturating_sub(1);
        let start = if hit.line.is_some() {
            target.saturating_sub(context_radius)
        } else {
            0
        };
        let end = if hit.line.is_some() {
            (target + context_radius + 1).min(lines.len())
        } else {
            16.min(lines.len())
        };
        let mut out = Vec::with_capacity(end.saturating_sub(start));
        for (idx, raw) in lines.iter().enumerate().take(end).skip(start) {
            let clean = sanitize(&raw.trim_end_matches('\r').replace('\t', "  "));
            let spans = self
                .matcher
                .as_ref()
                .map(|m| m.find_all_spans(&clean))
                .unwrap_or_default();
            let is_match = hit.line == Some(idx + 1) || !spans.is_empty();
            out.push(PreviewLine {
                line_no: idx + 1,
                text: clean,
                is_match,
                spans,
            });
        }
        let note = if hit.line.is_some_and(|l| l > lines.len()) {
            Some("Matched line beyond 4 MiB preview cap — press F3 to view".into())
        } else {
            None
        };
        (out, note)
    }
}

impl Drop for FindProvider {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
    }
}

impl Provider for FindProvider {
    fn source(&self) -> Source {
        Source::Find
    }

    fn title(&self) -> String {
        if self.spec.query.is_empty() {
            return format!(
                "Search in {} (Ctrl+F / F7 to search)",
                sanitize(&self.spec.root.display().to_string())
            );
        }
        let n = self.hits.len();
        let dirs = self.shared.dirs.load(Ordering::Relaxed);
        let count_lbl = match self.group {
            SearchGroup::Matches => format!("{n} hits"),
            SearchGroup::Files => format!("{} files ({n} hits)", self.groups.len()),
        };
        let state = if self.shared.done.load(Ordering::Relaxed) {
            count_lbl
        } else {
            format!("{count_lbl}, searching… {dirs} dirs")
        };
        format!(
            "Search \"{}\" [{}]: {state}",
            sanitize(&self.spec.query),
            self.spec.flags_summary()
        )
    }

    fn columns(&self) -> Vec<Column> {
        if self.is_name_only_table() {
            return vec![
                Column::new("Path", Constraint::Fill(1)),
                Column::new("Size", Constraint::Length(9)).right(),
                Column::new("Date", Constraint::Length(8)),
            ];
        }
        match self.group {
            SearchGroup::Matches => vec![
                Column::new("Path", Constraint::Fill(2)),
                Column::new("Line", Constraint::Length(6)).right(),
                Column::new("Match", Constraint::Fill(3)),
            ],
            SearchGroup::Files => vec![
                Column::new("Path", Constraint::Fill(2)),
                Column::new("Hits", Constraint::Length(6)).right(),
                Column::new("First match", Constraint::Fill(2)),
            ],
        }
    }

    fn items(&self) -> &[Item] {
        &self.items
    }

    fn refresh(&mut self) -> Result<()> {
        let hits = self
            .shared
            .hits
            .lock()
            .map(|h| h.clone())
            .unwrap_or_default();
        if hits.len() != self.hits.len() || (self.items.is_empty() && !hits.is_empty()) {
            self.hits = hits;
            self.rebuild_items();
        }
        Ok(())
    }

    fn status(&self, idx: usize) -> String {
        if self.spec.query.is_empty() {
            return "Press Ctrl+F or F7 to configure a search".into();
        }
        match self.selected_hit(idx) {
            Ok(h) => {
                let loc = match h.line {
                    Some(ln) => format!("{}:{ln}", self.relative(&h.path)),
                    None => self.relative(&h.path),
                };
                format!("{loc} · Enter Files · F3 View · F4 Edit · F5 Group · F7 New")
            }
            Err(_) if self.shared.done.load(Ordering::Relaxed) => {
                "No matches found — press F7 or Ctrl+F to refine".into()
            }
            Err(_) => "Searching…".into(),
        }
    }

    /// A folder opens; a file opens its folder with the cursor on it.
    fn activate(&mut self, idx: usize) -> Result<Nav> {
        let h = self.selected_hit(idx)?;
        if h.is_dir && !h.is_link {
            return Ok(Nav::OpenFiles {
                dir: h.path.clone(),
                select: None,
            });
        }
        Ok(Nav::OpenFiles {
            dir: h.path.parent().unwrap_or(&self.spec.root).to_path_buf(),
            select: h.path.file_name().map(|n| n.to_string_lossy().into_owned()),
        })
    }

    fn back(&mut self) -> Result<Nav> {
        Ok(Nav::OpenFiles {
            dir: self.spec.root.clone(),
            select: None,
        })
    }

    fn action(&self, key: u8, idx: usize) -> Option<ActionDef> {
        let h = self.selected_hit(idx).ok();
        match key {
            4 => Some(
                ActionDef::new("Edit")
                    .withheld_if(h.is_none(), "nothing selected")
                    .withheld_if(h.is_some_and(|h| h.is_dir), "a folder; Enter opens it"),
            ),
            5 => {
                let label = match self.group {
                    SearchGroup::Matches => "ByFile",
                    SearchGroup::Files => "Matches",
                };
                Some(ActionDef::new(label).withheld_if(self.hits.is_empty(), "no results yet"))
            }
            7 => Some(ActionDef::new("Search")),
            _ => None,
        }
    }

    fn perform(&mut self, key: u8, idx: usize, _ctx: &ActionCtx) -> Result<Outcome> {
        match key {
            4 => {
                let h = self.selected_hit(idx)?;
                if !h.path.exists() {
                    bail!("{} is gone", self.relative(&h.path));
                }
                Ok(Outcome::RunInTerminal(super::edit_in_terminal_at_line(
                    &self.editor,
                    &h.path,
                    h.line,
                )))
            }
            5 => {
                self.group = self.group.toggle();
                self.rebuild_items();
                let label = match self.group {
                    SearchGroup::Matches => "Showing individual matches",
                    SearchGroup::Files => "Grouped results by file",
                };
                Ok(Outcome::Done(label.into()))
            }
            7 => Ok(Outcome::OpenSearch),
            _ => bail!("F{key} does nothing here"),
        }
    }

    fn details(&self, idx: usize) -> Vec<(String, String)> {
        let Ok(h) = self.selected_hit(idx) else {
            return vec![];
        };
        let (date, time) = fmt_time(h.mtime);
        let mut rows = vec![
            ("Path".into(), sanitize(&h.path.display().to_string())),
            (
                "Size".into(),
                if h.is_dir {
                    "folder".into()
                } else {
                    format!("{} bytes", h.size)
                },
            ),
            ("Modified".into(), format!("{date} {time}")),
        ];
        if let Some(ln) = h.line {
            let col = h.col.map(|c| format!(":{c}")).unwrap_or_default();
            rows.push(("Match".into(), format!("line {ln}{col}")));
        }
        if let Some(snip) = &h.snippet {
            rows.push(("Line".into(), snip.clone()));
        }
        rows
    }

    fn search_detail(&self, idx: usize) -> Option<SearchDetailView> {
        let hit = self.selected_hit(idx).ok()?;
        let (date, time) = fmt_time(hit.mtime);
        let total_in_file = self
            .hits
            .iter()
            .filter(|h| h.path == hit.path && h.line.is_some())
            .count();
        let mut meta = vec![
            ("Path".into(), sanitize(&hit.path.display().to_string())),
            ("Query".into(), format!("\"{}\" ({})", sanitize(&self.spec.query), self.spec.flags_summary())),
            (
                "File".into(),
                if hit.is_dir {
                    format!("folder · {date} {time}")
                } else {
                    format!("{} · {date} {time}", human_size(hit.size))
                },
            ),
        ];
        if total_in_file > 0 {
            meta.push(("Hits".into(), format!("{total_in_file} in this file")));
        }

        let lang_hint = hit
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();

        let (preview_heading, preview, note) = match self.group {
            SearchGroup::Files => {
                let g = self.selected_group(idx)?;
                let mut lines = Vec::new();
                for &hi in g.hit_indices.iter().take(20) {
                    let h = &self.hits[hi];
                    if let (Some(ln), Some(snip)) = (h.line, &h.snippet) {
                        let spans = self
                            .matcher
                            .as_ref()
                            .map(|m| m.find_all_spans(snip))
                            .unwrap_or_default();
                        lines.push(PreviewLine {
                            line_no: ln,
                            text: snip.clone(),
                            is_match: true,
                            spans,
                        });
                    }
                }
                if lines.is_empty() {
                    let (ctx_lines, note) = self.build_context_preview(hit, 6);
                    ("File preview".into(), ctx_lines, note)
                } else {
                    let note = (total_in_file > 20)
                        .then(|| format!("Showing first 20 of {total_in_file} matches in this file"));
                    (format!("Matches in file ({total_in_file})"), lines, note)
                }
            }
            SearchGroup::Matches => {
                let (ctx_lines, note) = self.build_context_preview(hit, 6);
                let heading = match hit.line {
                    Some(ln) => format!("Context around line {ln}"),
                    None => "File preview".into(),
                };
                (heading, ctx_lines, note)
            }
        };

        Some(SearchDetailView {
            title: self.relative(&hit.path),
            meta,
            preview_heading,
            preview,
            lang_hint,
            note,
        })
    }

    fn search_location(&self, idx: usize) -> Option<SearchLocation> {
        let hit = self.selected_hit(idx).ok()?;
        if hit.is_dir {
            return None;
        }
        Some(SearchLocation {
            path: hit.path.clone(),
            line: hit.line,
            query: self.spec.query.clone(),
            regex: self.spec.regex,
            case_sensitive: self.spec.case_sensitive,
            whole_word: self.spec.whole_word,
        })
    }

    fn search_spec(&self) -> Option<SearchSpec> {
        Some(self.spec.clone())
    }

    fn search_hit_count(&self) -> Option<usize> {
        Some(self.hits.len())
    }

    fn viewable_path(&self, idx: usize) -> Option<PathBuf> {
        let h = self.selected_hit(idx).ok()?;
        (!h.is_dir && h.path.is_file()).then(|| h.path.clone())
    }

    fn configure(&mut self, config: &crate::config::Config) -> bool {
        self.editor = config.resolved_editor().0;
        false
    }

    fn streaming(&self) -> bool {
        !self.shared.done.load(Ordering::Relaxed)
    }

    fn refresh_every(&self) -> Option<Duration> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_match_by_substring_or_glob_ignoring_case() {
        assert!(name_matches("read", "README.md"));
        assert!(name_matches("*.RS", "main.rs"));
        assert!(!name_matches("*.rs", "main.rs.bak"));
        assert!(name_matches("a?c", "abc"));
        assert!(!name_matches("a?c", "ac"));
        assert!(name_matches("*a*b*", "xxaYYbzz"));
        assert!(!name_matches("x", "abc"));
    }

    #[test]
    fn walk_finds_nested_names_and_never_follows_links() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        fs::create_dir_all(d.join("a/b")).unwrap();
        fs::write(d.join("a/b/target.txt"), "x").unwrap();
        fs::write(d.join("other.txt"), "x").unwrap();
        // A loop: following it would never end.
        std::os::unix::fs::symlink(d, d.join("a/loop")).unwrap();
        let shared = FindShared::default();
        let n = walk(d, "target", &shared, &JobCtx::detached(None)).unwrap();
        assert_eq!(n, 1);
        let hits = shared.hits.lock().unwrap();
        assert_eq!(hits[0].path, d.join("a/b/target.txt"));
    }

    #[test]
    fn closing_the_panel_stops_the_walk() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        let shared = FindShared::default();
        shared.stop.store(true, Ordering::Relaxed);
        let err = walk(dir.path(), "x", &shared, &JobCtx::detached(None)).unwrap_err();
        assert!(err.to_string().contains("closed"), "{err}");
    }

    #[test]
    fn content_search_supports_regex_whole_word_glob_and_skips_binaries_and_noise() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        fs::create_dir_all(d.join("src")).unwrap();
        fs::create_dir_all(d.join("node_modules/pkg")).unwrap();
        fs::write(
            d.join("src/app.rs"),
            "let timeout_ms = 500;\nlet timeout = 42;\nlet TIMEOUT = 99;\n",
        )
        .unwrap();
        fs::write(d.join("src/readme.md"), "timeout = 123\n").unwrap();
        fs::write(d.join("src/bin.dat"), b"\x00\x01timeout = 999\x00").unwrap();
        fs::write(d.join("node_modules/pkg/index.js"), "const timeout = 1;\n").unwrap();

        // Regex + file glob + case-sensitive
        let mut spec = SearchSpec::new(d.to_path_buf());
        spec.query = r"timeout\s*=\s*\d+".into();
        spec.mode = SearchMode::Content;
        spec.file_glob = "*.rs".into();
        spec.regex = true;
        spec.case_sensitive = true;

        let shared = FindShared::default();
        let n = walk_spec(&spec, &shared, &JobCtx::detached(None)).unwrap();
        assert_eq!(n, 1);
        let hits = shared.hits.lock().unwrap();
        assert_eq!(hits[0].path, d.join("src/app.rs"));
        assert_eq!(hits[0].line, Some(2));
        assert!(hits[0].snippet.as_deref().unwrap().contains("timeout = 42"));

        // Whole-word case-insensitive should skip `timeout_ms` and skip binaries + node_modules
        let mut spec2 = SearchSpec::new(d.to_path_buf());
        spec2.query = "timeout".into();
        spec2.mode = SearchMode::Content;
        spec2.whole_word = true;
        let shared2 = FindShared::default();
        let n2 = walk_spec(&spec2, &shared2, &JobCtx::detached(None)).unwrap();
        // app.rs lines 2 and 3 + readme.md line 1 = 3 hits (not line 1 `timeout_ms`, not bin.dat, not node_modules)
        assert_eq!(n2, 3);
    }

    #[test]
    fn provider_groups_matches_by_file_and_builds_context_preview() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("config.toml");
        fs::write(
            &f,
            "line1\nline2\nneedle = 1\nline4\nneedle = 2\nline6\n",
        )
        .unwrap();

        let mut spec = SearchSpec::new(dir.path().to_path_buf());
        spec.query = "needle".into();
        spec.mode = SearchMode::Content;
        let (mut prov, _job) = FindProvider::start_spec(spec.clone()).unwrap();
        walk_spec(&spec, &prov.shared, &JobCtx::detached(None)).unwrap();
        prov.shared.done.store(true, Ordering::Relaxed);
        prov.refresh().unwrap();

        // Matches view: 2 rows
        assert_eq!(prov.items().len(), 2);
        let detail = prov.search_detail(0).unwrap();
        assert!(detail.preview.iter().any(|l| l.line_no == 3 && l.is_match && !l.spans.is_empty()));

        // F5 toggles to Files view: 1 grouped row with count "2"
        let ctx = ActionCtx {
            target_dir: None,
            input: None,
            dest: None,
            overwrite: false,
        };
        prov.perform(5, 0, &ctx).unwrap();
        assert_eq!(prov.items().len(), 1);
        assert_eq!(prov.items()[0].cols[0], "2");
        let grouped_detail = prov.search_detail(0).unwrap();
        assert_eq!(grouped_detail.preview.len(), 2);
    }

    #[test]
    fn mixed_name_and_content_hits_stack_files_above_content() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        // `aaa.sh` walks before `zzz.log`, so content hits arrive before filename hits.
        fs::write(d.join("aaa.sh"), "rm -f *.log\necho *.log\n").unwrap();
        fs::write(d.join("zzz.log"), "hello world\n").unwrap();

        let mut spec = SearchSpec::new(d.to_path_buf());
        spec.query = "*.log".into();
        spec.mode = SearchMode::Both;
        let (mut prov, _job) = FindProvider::start_spec(spec.clone()).unwrap();
        walk_spec(&spec, &prov.shared, &JobCtx::detached(None)).unwrap();
        prov.shared.done.store(true, Ordering::Relaxed);
        prov.refresh().unwrap();

        let items = prov.items();
        // Expect: [Header Files (1), zzz.log, Header Content (2), aaa.sh L1, aaa.sh L2]
        assert_eq!(items.len(), 5);
        assert_eq!(items[0].kind, ItemKind::Header);
        assert!(items[0].name.contains("Files (1)"), "{}", items[0].name);
        assert_eq!(items[1].name, "zzz.log");
        assert_eq!(items[2].kind, ItemKind::Header);
        assert!(items[2].name.contains("Content (2)"), "{}", items[2].name);
        assert_eq!(items[3].name, "aaa.sh");
        assert_eq!(items[3].cols[0], "1");
        assert_eq!(items[4].name, "aaa.sh");
        assert_eq!(items[4].cols[0], "2");
        assert!(prov.search_location(0).is_none());
        assert_eq!(prov.search_location(3).unwrap().line, Some(1));

        // F5 ByFile also keeps Files stacked above Content.
        let ctx = ActionCtx {
            target_dir: None,
            input: None,
            dest: None,
            overwrite: false,
        };
        prov.perform(5, 1, &ctx).unwrap();
        let grouped = prov.items();
        assert_eq!(grouped.len(), 4);
        assert_eq!(grouped[0].kind, ItemKind::Header);
        assert_eq!(grouped[1].name, "zzz.log");
        assert_eq!(grouped[2].kind, ItemKind::Header);
        assert_eq!(grouped[3].name, "aaa.sh");
        assert_eq!(grouped[3].cols[0], "2");
    }
}
