//! Bounded payload page ranges, shared by both inspectors.

use std::ops::Range;

use crate::body::MAX_INLINE_TEXT_BYTES;

pub const HEX_PAGE_BYTES: usize = 4 * 1024;

#[must_use]
pub fn text_page_count(bytes: usize) -> usize {
    bytes.div_ceil(MAX_INLINE_TEXT_BYTES).max(1)
}

#[must_use]
pub fn text_page_range(text: &str, page: usize) -> Range<usize> {
    let page = page.min(text_page_count(text.len()) - 1);
    let start = page * MAX_INLINE_TEXT_BYTES;
    let end = text.len().min(start + MAX_INLINE_TEXT_BYTES);
    text.floor_char_boundary(start)..text.floor_char_boundary(end)
}

#[must_use]
pub fn text_page_at(text: &str, offset: usize) -> usize {
    let page = offset / MAX_INLINE_TEXT_BYTES;
    if page + 1 < text_page_count(text.len()) && offset >= text_page_range(text, page).end {
        page + 1
    } else {
        page
    }
}

#[must_use]
pub fn hex_page_count(bytes: usize) -> usize {
    bytes.div_ceil(HEX_PAGE_BYTES).max(1)
}

#[must_use]
pub fn hex_page_range(bytes: usize, page: usize) -> Range<usize> {
    let start = page.min(hex_page_count(bytes) - 1) * HEX_PAGE_BYTES;
    start..(start + HEX_PAGE_BYTES).min(bytes)
}
