//! Incremental, bounded literal search. Positions are byte ranges in the
//! displayed source, so navigation and highlighting use the same matches.

use std::{
    borrow::Cow,
    ops::Range,
    sync::atomic::{AtomicU64, Ordering},
};

const SCAN_BYTES_PER_FRAME: usize = 128 * 1024;
const MAX_MATCHES: usize = 4096;

static NEXT_FIND_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Hit {
    pub region: usize,
    pub bytes: Range<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct MatchHighlight {
    pub bytes: Range<usize>,
    pub active: bool,
}

#[derive(Debug)]
pub(super) struct Find {
    id: u64,
    query: String,
    hits: Vec<Hit>,
    cursor: usize,
    active: usize,
    complete: bool,
    capped: bool,
    jump: bool,
    version: u64,
}

impl Default for Find {
    fn default() -> Self {
        Self {
            id: NEXT_FIND_ID.fetch_add(1, Ordering::Relaxed),
            query: String::new(),
            hits: Vec::new(),
            cursor: 0,
            active: 0,
            complete: false,
            capped: false,
            jump: false,
            version: 0,
        }
    }
}

impl Find {
    pub(super) fn with_query(query: &str) -> Self {
        Self {
            query: query.to_owned(),
            ..Self::default()
        }
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    fn bump_version(&mut self) {
        self.version = self.version.wrapping_add(1);
    }

    pub fn version(&self) -> u64 {
        if self.searching() {
            self.version.max(1)
        } else {
            0
        }
    }

    pub fn reset(&mut self) {
        self.hits.clear();
        self.cursor = 0;
        self.active = 0;
        self.complete = false;
        self.capped = false;
        self.jump = true;
        self.bump_version();
    }

    pub fn searching(&self) -> bool {
        !self.query.is_empty()
    }

    pub fn controls(&mut self, ui: &mut egui::Ui, scan: impl FnOnce(&mut Self)) {
        ui.horizontal_wrapped(|ui| {
            let entry = ui.add(
                egui::TextEdit::singleline(&mut self.query)
                    .hint_text("Find in body")
                    .desired_width(132.0_f32.min((ui.available_width() - 12.0).max(24.0)))
                    .return_key(None)
                    .char_limit(256),
            );
            entry.clone().on_hover_text("Case-sensitive literal search");
            if entry.changed() {
                self.reset();
            }
            if !self.searching() {
                return;
            }
            if !self.complete {
                scan(self);
            }
            let previous = ui
                .add_enabled(self.hits.len() > 1, egui::Button::new("Prev match"))
                .clicked();
            let next = ui
                .add_enabled(self.hits.len() > 1, egui::Button::new("Next match"))
                .clicked();
            let enter = entry.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if self.hits.len() > 1 && (previous || next || enter) {
                let backwards = previous || (enter && ui.input(|i| i.modifiers.shift));
                self.step(backwards);
            }
            let current = if self.hits.is_empty() {
                0
            } else {
                self.active + 1
            };
            let suffix = if self.capped { "+" } else { "" };
            ui.label(format!("{current} / {}{suffix}", self.hits.len()))
                .on_hover_text("Current match / matches found");
            if !self.complete {
                ui.ctx().request_repaint();
            }
        });
    }

    pub(super) fn show_status(&self, ui: &mut egui::Ui) {
        if self.capped {
            ui.weak(format!("Showing only the first {MAX_MATCHES} matches"));
        } else if self.searching() {
            ui.weak(if self.complete {
                "Search complete"
            } else {
                "Searching…"
            });
        }
    }

    fn step(&mut self, backwards: bool) {
        let count = self.hits.len();
        self.active = if backwards {
            (self.active + count - 1) % count
        } else {
            (self.active + 1) % count
        };
        self.jump = true;
        self.bump_version();
    }

    pub fn scan_text(&mut self, text: &str) {
        let start = self.cursor;
        let rest = &text[start..];
        let scan_len = sift_core::body::bounded_text(rest, SCAN_BYTES_PER_FRAME).len();
        // Include enough lookahead for a match straddling the scan boundary.
        let window = sift_core::body::bounded_text(rest, scan_len + self.query.len() - 1);
        self.cursor = self
            .record(0, window, start, scan_len)
            .max(start + scan_len);
        self.complete = self.capped || self.cursor == text.len();
    }

    pub fn scan_regions<'a>(
        &mut self,
        count: usize,
        mut region: impl FnMut(usize) -> Cow<'a, str>,
    ) {
        let mut budget = SCAN_BYTES_PER_FRAME;
        while self.cursor < count && budget > 0 && !self.capped {
            let text = region(self.cursor);
            self.record(self.cursor, &text, 0, text.len());
            self.cursor += 1;
            budget = budget.saturating_sub(text.len().max(64));
        }
        self.complete = self.capped || self.cursor == count;
    }

    fn record(&mut self, region: usize, text: &str, offset: usize, start_limit: usize) -> usize {
        let mut end = offset;
        let before = self.hits.len();
        for (start, found) in text.match_indices(&self.query) {
            if start >= start_limit {
                break;
            }
            if self.hits.len() == MAX_MATCHES {
                self.capped = true;
                break;
            }
            end = offset + start + found.len();
            self.hits.push(Hit {
                region,
                bytes: (offset + start)..end,
            });
        }
        if self.hits.len() != before {
            self.bump_version();
        }
        end
    }

    #[cfg(test)]
    pub fn search_text_for_test(&mut self, query: &str, text: &str) {
        self.query = query.to_owned();
        self.reset();
        while !self.complete {
            self.scan_text(text);
        }
    }

    pub fn take_jump(&mut self) -> Option<Hit> {
        let hit = self.hits.get(self.active).filter(|_| self.jump)?.clone();
        self.jump = false;
        Some(hit)
    }

    pub fn active_hit(&self) -> Option<&Hit> {
        self.hits.get(self.active)
    }

    /// Collect sorted, non-overlapping match spans relative to `offset..offset + len`
    /// within `region`.
    pub fn matches_in_window(
        &self,
        region: usize,
        offset: usize,
        len: usize,
    ) -> Vec<MatchHighlight> {
        if !self.searching() || self.hits.is_empty() || len == 0 {
            return Vec::new();
        }
        let end = offset.saturating_add(len);
        let first = self.hits.partition_point(|hit| {
            hit.region < region || (hit.region == region && hit.bytes.end <= offset)
        });
        let mut out = Vec::new();
        for (index, hit) in self.hits.iter().enumerate().skip(first) {
            if hit.region != region || hit.bytes.start >= end {
                break;
            }
            let start = hit.bytes.start.saturating_sub(offset);
            let stop = hit.bytes.end.min(end).saturating_sub(offset);
            if start < stop {
                out.push(MatchHighlight {
                    bytes: start..stop,
                    active: index == self.active,
                });
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_search_finishes_across_chunks_and_wraps_between_matches() {
        let mut find = Find {
            query: "tag🦀".into(),
            ..Find::default()
        };
        let text = format!("{}tag🦀 tag🦀 TAG🦀", "a".repeat(SCAN_BYTES_PER_FRAME - 1));
        find.reset();
        find.scan_text(&text);
        assert!(!find.complete);
        assert_eq!(
            find.take_jump().expect("first match").bytes.start,
            SCAN_BYTES_PER_FRAME - 1
        );
        find.scan_text(&text);
        assert!(find.complete);
        assert_eq!(find.hits.len(), 2);
        find.step(true);
        assert_eq!(&text[find.take_jump().expect("last match").bytes], "tag🦀");
        assert_eq!(find.active, 1);
        find.step(false);
        assert_eq!(find.active, 0);
    }

    #[test]
    fn region_search_preserves_order_and_caps_dense_queries() {
        let mut find = Find {
            query: "ab".into(),
            ..Find::default()
        };
        let many = "ab".repeat(MAX_MATCHES);
        let regions = ["none", "ab ab", many.as_str()];
        find.scan_regions(regions.len(), |i| Cow::Borrowed(regions[i]));
        assert!(find.complete && find.capped);
        assert_eq!(find.hits.len(), MAX_MATCHES);
        assert_eq!(
            find.hits[1],
            Hit {
                region: 1,
                bytes: 3..5
            }
        );
    }
}
