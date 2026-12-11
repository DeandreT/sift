//! Bounded text paging so inline layout cost does not grow with payload size.

use std::ops::Range;

use sift_core::body::MAX_INLINE_TEXT_BYTES;

use super::{
    payload_find::{Find, Hit},
    syntax::{self, MAX_SYNTAX_BYTES_COMPOSER, MAX_SYNTAX_BYTES_INSPECTOR, SyntaxLanguage},
};

const HEX_PAGE_BYTES: usize = 4 * 1024;

// `page_range` may back up `start` by up to 3 bytes for a UTF-8 char boundary.
pub(super) const MAX_PAGE_BYTES: usize = MAX_INLINE_TEXT_BYTES + 3;

// Allow typing into a full page without resetting its cursor on each key.
const MAX_EDIT_TEXT_BYTES: usize = MAX_INLINE_TEXT_BYTES * 2;

pub(crate) fn page_count(bytes: usize) -> usize {
    bytes.div_ceil(MAX_INLINE_TEXT_BYTES).max(1)
}

pub(crate) fn page_range(text: &str, page: usize) -> Range<usize> {
    let page = page.min(page_count(text.len()) - 1);
    let mut start = page * MAX_INLINE_TEXT_BYTES;
    let mut end = text.len().min(start + MAX_INLINE_TEXT_BYTES);
    while !text.is_char_boundary(start) {
        start -= 1;
    }
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    start..end
}

pub(crate) fn page_controls(ui: &mut egui::Ui, bytes: usize, page: &mut usize) -> bool {
    numbered_pages(ui, page_count(bytes), page)
}

fn numbered_pages(ui: &mut egui::Ui, count: usize, page: &mut usize) -> bool {
    let before = *page;
    *page = (*page).min(count - 1);
    ui.horizontal_wrapped(|ui| {
        if ui
            .add_enabled(*page > 0, egui::Button::new("Previous"))
            .clicked()
        {
            *page -= 1;
        }
        ui.label(format!("Page {} of {count}", *page + 1));
        if ui
            .add_enabled(*page + 1 < count, egui::Button::new("Next"))
            .clicked()
        {
            *page += 1;
        }
        let mut number = *page + 1;
        if ui
            .add(
                egui::DragValue::new(&mut number)
                    .range(1..=count)
                    .prefix("Go to "),
            )
            .changed()
        {
            *page = number - 1;
        }
    });
    before != *page
}

pub(super) fn hex_page_count(bytes: &[u8]) -> usize {
    bytes.len().div_ceil(HEX_PAGE_BYTES).max(1)
}

fn hex_page_range(bytes: &[u8], page: usize) -> Range<usize> {
    let start = page * HEX_PAGE_BYTES;
    start..(start + HEX_PAGE_BYTES).min(bytes.len())
}

pub(super) fn hex_page(bytes: &[u8], page: usize) -> String {
    let range = hex_page_range(bytes, page);
    sift_core::body::hex_lines(&bytes[range.clone()], range.start)
}

fn show_source_range(
    ui: &mut egui::Ui,
    find: &Find,
    source: &str,
    range: &Range<usize>,
    total: usize,
) {
    ui.horizontal_wrapped(|ui| {
        ui.weak(source);
        if range.is_empty() {
            ui.weak("0 bytes");
        } else {
            ui.weak(format!(
                "Bytes {}–{} of {total}",
                range.start + 1,
                range.end
            ));
        }
        ui.weak("Find: all pages");
        find.show_status(ui);
    });
}

pub(super) fn show_hex(
    ui: &mut egui::Ui,
    (bytes, source): (&[u8], &str),
    page: &mut usize,
    find: &Find,
    jump: Option<Hit>,
    reset_scroll: bool,
) {
    if let Some(hit) = &jump {
        *page = hit.region;
    }
    let count = hex_page_count(bytes);
    let moved = count > 1 && numbered_pages(ui, count, page);
    let range = hex_page_range(bytes, *page);
    show_source_range(ui, find, source, &range, bytes.len());
    if bytes.is_empty() {
        ui.label("No raw bytes.");
        return;
    }
    let formatted = sift_core::body::hex_lines(&bytes[range.clone()], range.start);
    let jump = jump
        .filter(|hit| hit.region == *page)
        .map(|hit| hit.bytes.start);
    let mut scroll = egui::ScrollArea::vertical()
        .id_salt("payload-hex-scroll")
        .auto_shrink([false, false]);
    if reset_scroll || moved {
        scroll = scroll.vertical_scroll_offset(0.0);
    }
    scroll.show(ui, |ui| {
        highlight_preview(
            ui,
            &formatted,
            SyntaxLanguage::HexDump,
            find,
            *page,
            0,
            jump,
        );
    });
}

pub(super) fn show_text(
    ui: &mut egui::Ui,
    (text, source): (&str, &str),
    language: SyntaxLanguage,
    page: &mut usize,
    find: &Find,
    jump: Option<Hit>,
    reset_scroll: bool,
) {
    if let Some(hit) = &jump {
        let mut target = hit.bytes.start / MAX_INLINE_TEXT_BYTES;
        if target + 1 < page_count(text.len()) && hit.bytes.start >= page_range(text, target).end {
            target += 1;
        }
        *page = target;
    }
    let moved = page_count(text.len()) > 1 && page_controls(ui, text.len(), page);
    let range = page_range(text, *page);
    show_source_range(ui, find, source, &range, text.len());
    let jump = jump
        .filter(|hit| range.contains(&hit.bytes.start))
        .map(|hit| hit.bytes.start - range.start);
    let mut scroll = egui::ScrollArea::vertical()
        .id_salt("payload-text-scroll")
        .auto_shrink([false, false]);
    if reset_scroll || moved {
        scroll = scroll.vertical_scroll_offset(0.0);
    }
    scroll.show(ui, |ui| {
        let visible = &text[range.clone()];
        highlight_preview(ui, visible, language, find, 0, range.start, jump);
    });
}

fn highlight_preview(
    ui: &mut egui::Ui,
    text: &str,
    language: SyntaxLanguage,
    find: &Find,
    region: usize,
    offset: usize,
    jump: Option<usize>,
) {
    let mut visible = text;
    let mut layouter = |ui: &egui::Ui, _: &dyn egui::TextBuffer, width: f32| {
        syntax::layout_galley(
            ui,
            text,
            language,
            MAX_PAGE_BYTES.max(MAX_SYNTAX_BYTES_INSPECTOR),
            width,
            Some((find, region, offset)),
            None,
        )
    };
    let output = egui::TextEdit::multiline(&mut visible)
        .code_editor()
        .desired_width(f32::INFINITY)
        .layouter(&mut layouter)
        .show(ui);
    if let Some(byte) = jump {
        let cursor = egui::text::CCursor::new(text[..byte].chars().count());
        let rect = output
            .galley
            .pos_from_cursor(cursor)
            .translate(output.galley_pos.to_vec2());
        ui.scroll_to_rect(rect, Some(egui::Align::Center));
    }
}

#[derive(Debug)]
pub(crate) struct PagedEditor {
    page: usize,
    range: Range<usize>,
    text: String,
    source_ptr: usize,
    source_len: usize,
}

impl PagedEditor {
    fn new(body: &str, page: usize) -> Self {
        let page = page.min(page_count(body.len()) - 1);
        let range = page_range(body, page);
        Self {
            page,
            text: body[range.clone()].to_owned(),
            range,
            source_ptr: body.as_ptr() as usize,
            source_len: body.len(),
        }
    }

    fn current(&self, body: &str) -> bool {
        self.source_ptr == body.as_ptr() as usize
            && self.source_len == body.len()
            && self.text.len() <= MAX_EDIT_TEXT_BYTES
    }

    #[cfg(test)]
    pub(crate) fn visible_bytes(&self) -> usize {
        self.text.len()
    }

    fn apply(&mut self, body: &mut String) {
        body.replace_range(self.range.clone(), &self.text);
        self.range.end = self.range.start + self.text.len();
        self.source_ptr = body.as_ptr() as usize;
        self.source_len = body.len();
    }
}

// TextEdit processes paste before layout. Cap that layout too, then let the
// next frame page the complete insertion; never cap the editable buffer.
pub(crate) fn editor(
    ui: &mut egui::Ui,
    body: &mut String,
    state: &mut Option<PagedEditor>,
    language: SyntaxLanguage,
) -> egui::Response {
    let mut layouter = |ui: &egui::Ui, buffer: &dyn egui::TextBuffer, wrap_width: f32| {
        let text = sift_core::body::bounded_text(buffer.as_str(), MAX_EDIT_TEXT_BYTES);
        syntax::layout_galley(
            ui,
            text,
            language,
            MAX_SYNTAX_BYTES_COMPOSER,
            wrap_width,
            None,
            None,
        )
    };
    if body.len() <= MAX_INLINE_TEXT_BYTES {
        *state = None;
        return ui.add(
            egui::TextEdit::multiline(body)
                .code_editor()
                .layouter(&mut layouter)
                .hint_text("message body")
                .desired_rows(8)
                .desired_width(f32::INFINITY),
        );
    }
    let page = state.as_ref().map_or(0, |editor| editor.page);
    if state.as_ref().is_none_or(|editor| !editor.current(body)) {
        *state = Some(PagedEditor::new(body, page));
    }
    let editor = state.as_mut().expect("paged editor initialized");
    ui.label(format!(
        "Large payload: {} bytes. Edit one page at a time; the complete body will be sent.",
        body.len()
    ));
    if page_controls(ui, body.len(), &mut editor.page) {
        *editor = PagedEditor::new(body, editor.page);
    }
    ui.label(
        egui::RichText::new(format!(
            "Bytes {}–{} of {}",
            editor.range.start + 1,
            editor.range.end,
            body.len()
        ))
        .weak(),
    );
    let response = ui.add(
        egui::TextEdit::multiline(&mut editor.text)
            .id_salt(("payload-page", editor.page))
            .code_editor()
            .layouter(&mut layouter)
            .desired_rows(8)
            .desired_width(f32::INFINITY),
    );
    if response.changed() {
        editor.apply(body);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_reassemble_unicode_body_without_gaps_or_split_characters() {
        let body = "🦀é中".repeat(20_000);
        let reconstructed: String = (0..page_count(body.len()))
            .map(|page| &body[page_range(&body, page)])
            .collect();
        assert_eq!(reconstructed, body);
        for page in 0..page_count(body.len()) {
            assert!(page_range(&body, page).len() <= MAX_INLINE_TEXT_BYTES + 3);
        }
    }

    #[test]
    fn editing_middle_page_preserves_every_byte_outside_the_edit() {
        let mut body = "a".repeat(1_400_000);
        let mut editor = PagedEditor::new(&body, 17);
        let original = editor.range.clone();
        editor.text.replace_range(100..105, "changed 🦀");
        editor.apply(&mut body);
        assert_eq!(
            &body[..original.start + 100],
            "a".repeat(original.start + 100)
        );
        assert!(body[original.start + 100..].starts_with("changed 🦀"));
        assert!(body[editor.range.end..].chars().all(|c| c == 'a'));
        assert_eq!(body.len(), 1_400_000 - 5 + "changed 🦀".len());
        assert!(editor.current(&body));
    }

    #[test]
    fn large_paste_is_saved_in_full_while_that_frames_layout_stays_bounded() {
        let mut body = "a".repeat(1_400_000);
        let paste = "🦀".repeat(350_000);
        let mut state = None;
        let ctx = egui::Context::default();
        for frame in 0..3 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1000.0, 900.0),
                )),
                events: if frame == 1 {
                    vec![egui::Event::Paste(paste.clone())]
                } else {
                    Vec::new()
                },
                ..Default::default()
            };
            let output = ctx.run_ui(input, |ui| {
                let response = editor(ui, &mut body, &mut state, SyntaxLanguage::Plain);
                if frame == 0 {
                    response.request_focus();
                }
            });
            for shape in output.shapes {
                if let egui::epaint::Shape::Text(text) = shape.shape {
                    assert!(
                        text.galley.text().len() <= MAX_EDIT_TEXT_BYTES,
                        "paste layout must remain bounded"
                    );
                }
            }
        }
        assert_eq!(body.len(), 1_400_000 + paste.len());
        assert!(body.contains(&paste));
        assert!(
            state.as_ref().expect("large body is paged").visible_bytes()
                <= MAX_INLINE_TEXT_BYTES + 3
        );
    }
}
