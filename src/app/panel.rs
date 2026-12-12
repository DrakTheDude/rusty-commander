//! Panel state: active provider, cursor, filter, and multi-row marks.

use std::path::PathBuf;
use std::time::Instant;

use anyhow::Result;
use ratatui::widgets::TableState;

use crate::provider::Provider;

pub struct Panel {
    pub provider: Box<dyn Provider>,
    pub cursor: usize,
    pub state: TableState,
    /// Where a Files provider goes back to after the panel showed something else.
    pub last_dir: PathBuf,
    pub(super) last_refresh: Instant,
    /// F10 Search: only rows whose name contains this (any case) are shown. Empty = all.
    /// The cursor stays an index into the provider's items; the filter only hides rows.
    pub filter: String,
    /// Typing into the filter right now (the command line shows it).
    pub searching: bool,
    /// Marked rows (Insert, Shift+arrows, + - *), by item key. F-keys that take several
    /// items act on these instead of the cursor row.
    pub marks: std::collections::HashSet<String>,
}

impl Panel {
    pub(super) fn new(provider: Box<dyn Provider>, last_dir: PathBuf) -> Self {
        Self {
            provider,
            cursor: 0,
            state: TableState::default(),
            last_dir,
            last_refresh: Instant::now(),
            filter: String::new(),
            searching: false,
            marks: Default::default(),
        }
    }

    /// A row that can carry a mark: not `..`, not a section header.
    pub fn markable(&self, idx: usize) -> bool {
        use crate::provider::ItemKind::{Header, Up};
        self.provider
            .items()
            .get(idx)
            .is_some_and(|i| !matches!(i.kind, Up | Header))
    }

    pub fn toggle_mark(&mut self, idx: usize) {
        if !self.markable(idx) {
            return;
        }
        let k = self.provider.items()[idx].key.clone();
        if !self.marks.remove(&k) {
            self.marks.insert(k);
        }
    }

    /// Marked rows in listing order.
    pub fn marked(&self) -> Vec<usize> {
        (0..self.provider.items().len())
            .filter(|&i| self.marks.contains(&self.provider.items()[i].key))
            .collect()
    }

    /// `+` / `-` with a pattern (as Ctrl+F reads it: `*.txt`, or part of a name), among the
    /// rows on screen. Returns how many changed.
    pub fn mark_matching(&mut self, pattern: &str, on: bool) -> usize {
        let keys: Vec<String> = self
            .visible()
            .into_iter()
            .filter(|&i| self.markable(i))
            .map(|i| &self.provider.items()[i])
            .filter(|it| crate::provider::find::name_matches(pattern, &it.name))
            .map(|it| it.key.clone())
            .collect();
        keys.into_iter()
            .filter(|k| {
                if on {
                    self.marks.insert(k.clone())
                } else {
                    self.marks.remove(k)
                }
            })
            .count()
    }

    /// `*`: marked rows on screen become unmarked and the rest marked.
    pub fn invert_marks(&mut self) {
        for i in self.visible() {
            self.toggle_mark(i);
        }
    }

    /// Marks follow keys: drop the ones whose item is gone.
    pub(super) fn prune_marks(&mut self) {
        if self.marks.is_empty() {
            return;
        }
        let present: std::collections::HashSet<&String> =
            self.provider.items().iter().map(|i| &i.key).collect();
        self.marks.retain(|k| present.contains(k));
    }

    /// Does the row pass the filter? ".." always does: the way out stays on screen.
    pub fn matches(&self, idx: usize) -> bool {
        let Some(item) = self.provider.items().get(idx) else {
            return false;
        };
        if item.kind == crate::provider::ItemKind::Header {
            return self.filter.is_empty(); // section titles mean nothing in a filtered list
        }
        self.filter.is_empty()
            || item.kind == crate::provider::ItemKind::Up
            || item
                .name
                .to_lowercase()
                .contains(&self.filter.to_lowercase())
    }

    /// Row numbers (provider indices) on screen, in order.
    pub fn visible(&self) -> Vec<usize> {
        (0..self.provider.items().len())
            .filter(|&i| self.matches(i))
            .collect()
    }

    /// Rows the cursor may rest on: shown, and not a section header.
    pub fn selectable(&self) -> Vec<usize> {
        self.visible()
            .into_iter()
            .filter(|&i| self.provider.items()[i].kind != crate::provider::ItemKind::Header)
            .collect()
    }

    /// Is there an item under the cursor that the person can see? Acting on a row the filter
    /// hides would act on something not on screen.
    pub fn has_selection(&self) -> bool {
        self.filter.is_empty() || self.matches(self.cursor)
    }

    /// After the filter or the listing changed: if the cursor's row is hidden, go to the
    /// first row that is shown.
    pub(super) fn fit_cursor(&mut self) {
        let ok = self.selectable();
        if !ok.contains(&self.cursor)
            && let Some(&next) = ok.iter().find(|&&i| i > self.cursor).or(ok.first())
        {
            self.cursor = next;
        }
    }

    /// While typing: put the cursor on the first real match, unless it is already on one.
    /// ("..") always passes the filter, so without this the cursor would sit on it.
    pub(super) fn jump_to_match(&mut self) {
        let up = |p: &Self, i: usize| p.provider.items()[i].kind == crate::provider::ItemKind::Up;
        if self.filter.is_empty() || (self.matches(self.cursor) && !up(self, self.cursor)) {
            self.fit_cursor();
            return;
        }
        if let Some(i) = self.visible().into_iter().find(|&i| !up(self, i)) {
            self.cursor = i;
        } else {
            self.fit_cursor();
        }
    }

    pub(super) fn clear_filter(&mut self) {
        self.filter.clear();
        self.searching = false;
    }

    /// A new listing (another folder or source): old marks mean nothing in it.
    pub(super) fn new_listing(&mut self) {
        self.clear_filter();
        self.marks.clear();
    }

    pub(super) fn key_at(&self, idx: usize) -> Option<String> {
        self.provider.items().get(idx).map(|i| i.key.clone())
    }

    pub fn index_of(&self, key: &str) -> Option<usize> {
        self.provider.items().iter().position(|i| i.key == key)
    }

    /// Re-read, keeping the cursor on the same item (by key) rather than the same row number.
    pub(super) fn refresh(&mut self) -> Result<()> {
        let keep = self.key_at(self.cursor);
        let r = self.provider.refresh();
        self.last_refresh = Instant::now();
        if let Some(i) = keep.and_then(|k| self.index_of(&k)) {
            self.cursor = i;
        }
        self.clamp();
        self.fit_cursor();
        self.prune_marks();
        r
    }

    /// Drain background provider updates (e.g. async Kubernetes fetch, slow-mount metadata),
    /// keeping the cursor anchored on the same item key when rows change.
    pub(super) fn poll(&mut self) -> bool {
        let keep = self.key_at(self.cursor).filter(|k| k != "loading");
        if !self.provider.poll() {
            return false;
        }
        if let Some(i) = keep.and_then(|k| self.index_of(&k)) {
            self.cursor = i;
        } else {
            self.cursor = 0;
        }
        self.clamp();
        self.fit_cursor();
        self.prune_marks();
        true
    }

    pub(super) fn clamp(&mut self) {
        let n = self.provider.items().len();
        self.cursor = self.cursor.min(n.saturating_sub(1));
    }
}
