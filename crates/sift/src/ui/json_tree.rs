//! A bounded JSON tree with stable node indices for folding and search.

use std::{borrow::Cow, fmt::Write as _};

use sift_core::body::{JsonValue, push_jsonpath_key};

use super::payload_find::{Find, Hit};
use crate::icons::{Icon, icon};

#[derive(Debug)]
enum Member {
    Root,
    Key(String),
    Index(usize),
}

#[derive(Debug)]
struct Node {
    member: Member,
    parent: Option<usize>,
    depth: usize,
    end: usize,
    label: String,
    open: bool,
}

#[derive(Debug)]
pub(super) struct JsonTree {
    value: JsonValue,
    nodes: Vec<Node>,
    selected: usize,
}

impl JsonTree {
    pub fn new(value: JsonValue) -> Self {
        let mut nodes = Vec::new();
        flatten(&mut nodes, &value, Member::Root, None, 0);
        Self {
            value,
            nodes,
            selected: 0,
        }
    }

    fn lineage(&self, index: usize) -> impl Iterator<Item = &Node> {
        let mut lineage = Vec::new();
        let mut next = Some(index);
        while let Some(index) = next {
            let node = &self.nodes[index];
            lineage.push(node);
            next = node.parent;
        }
        lineage.into_iter().rev()
    }

    fn path(&self) -> String {
        let mut path = String::new();
        for node in self.lineage(self.selected) {
            match &node.member {
                Member::Root => path.push('$'),
                Member::Key(key) => push_jsonpath_key(&mut path, key),
                Member::Index(index) => {
                    let _ = write!(path, "[{index}]");
                }
            }
        }
        path
    }

    fn selected_value(&self) -> &JsonValue {
        let mut value = &self.value;
        for node in self.lineage(self.selected) {
            value = match &node.member {
                Member::Root => value,
                Member::Key(key) => &value[key],
                Member::Index(index) => &value[*index],
            };
        }
        value
    }

    pub fn scan(&self, find: &mut Find) {
        find.scan_regions(self.nodes.len(), |i| Cow::Borrowed(&self.nodes[i].label));
    }

    pub fn show(&mut self, ui: &mut egui::Ui, find: &Find, jump: Option<&Hit>, reset_scroll: bool) {
        ui.horizontal_wrapped(|ui| {
            if ui.button("Expand all").clicked() {
                self.nodes.iter_mut().for_each(|node| node.open = true);
            }
            if ui.button("Collapse all").clicked() {
                self.nodes.iter_mut().for_each(|node| node.open = false);
                self.selected = 0;
            }
            if ui.button("Copy JSONPath").clicked() {
                ui.ctx().copy_text(self.path());
            }
            if ui.button("Copy value").clicked() {
                ui.ctx().copy_text(self.selected_value().to_string());
            }
        });
        if let Some(hit) = jump {
            self.selected = hit.region;
            let mut parent = self.nodes[hit.region].parent;
            while let Some(index) = parent {
                let node = &mut self.nodes[index];
                node.open = true;
                parent = node.parent;
            }
        }
        let path = self.path();
        ui.add(egui::Label::new(egui::RichText::new(&path).monospace()).truncate())
            .on_hover_text(path);

        let mut visible = Vec::new();
        let mut index = 0;
        while let Some(node) = self.nodes.get(index) {
            visible.push(index);
            index = if node.open { index + 1 } else { node.end };
        }
        let row_height = ui.spacing().interact_size.y;
        let mut scroll = egui::ScrollArea::vertical()
            .id_salt("json-tree-scroll")
            .auto_shrink([false, false]);
        if let Some(row) = jump.and_then(|hit| visible.binary_search(&hit.region).ok()) {
            let stride = row_height + ui.spacing().item_spacing.y;
            #[allow(clippy::cast_precision_loss)] // bounded tree indices
            let offset = row as f32 * stride - ui.available_height() * 0.4;
            scroll = scroll.vertical_scroll_offset(offset.max(0.0));
        } else if reset_scroll {
            scroll = scroll.vertical_scroll_offset(0.0);
        }
        scroll.show_rows(ui, row_height, visible.len(), |ui, rows| {
            for row in rows {
                self.show_row(ui, visible[row], find);
            }
        });
    }

    fn show_row(&mut self, ui: &mut egui::Ui, index: usize, find: &Find) {
        let node = &mut self.nodes[index];
        ui.horizontal(|ui| {
            #[allow(clippy::cast_precision_loss)] // bounded nesting
            ui.add_space((node.depth as f32 * 12.0).min(ui.available_width() * 0.25));
            if node.end > index + 1 {
                let (toggle, action) = if node.open {
                    (Icon::ChevronDown, "Collapse node")
                } else {
                    (Icon::ChevronRight, "Expand node")
                };
                let button = ui.small_button(icon(toggle)).on_hover_text(action);
                button.widget_info(|| {
                    egui::WidgetInfo::labeled(egui::WidgetType::Button, button.enabled(), action)
                });
                if button.clicked() {
                    node.open = !node.open;
                    if !node.open && index < self.selected && self.selected < node.end {
                        self.selected = index;
                    }
                    ui.ctx().request_repaint();
                }
            } else {
                ui.add_space(14.0);
            }
            let start = find
                .active_hit()
                .filter(|hit| hit.region == index)
                .map_or(0, |hit| {
                    let font = egui::TextStyle::Monospace.resolve(ui.style());
                    let width = ui.fonts_mut(|fonts| fonts.glyph_width(&font, 'm'));
                    #[allow(clippy::cast_precision_loss)] // the label is bounded
                    let prefix_width = node.label[..hit.bytes.start].chars().count() as f32 * width;
                    if prefix_width < ui.available_width() - 40.0 {
                        return 0;
                    }
                    let mut offset = hit.bytes.start.saturating_sub(8);
                    while !node.label.is_char_boundary(offset) {
                        offset -= 1;
                    }
                    offset
                });
            if start != 0 {
                ui.label("…");
            }
            let label = find.layout(
                ui,
                &node.label[start..],
                index,
                start,
                ui.visuals().text_color(),
            );
            if ui
                .add(egui::Button::selectable(self.selected == index, label).truncate())
                .clicked()
            {
                self.selected = index;
                ui.ctx().request_repaint();
            }
        });
    }
}

fn flatten(
    nodes: &mut Vec<Node>,
    value: &JsonValue,
    member: Member,
    parent: Option<usize>,
    depth: usize,
) {
    let index = nodes.len();
    let name = match &member {
        Member::Root => "$".to_owned(),
        Member::Key(key) => JsonValue::String(key.clone()).to_string(),
        Member::Index(index) => format!("[{index}]"),
    };
    let preview = match value {
        JsonValue::Array(items) if items.is_empty() => "[]".to_owned(),
        JsonValue::Object(fields) if fields.is_empty() => "{}".to_owned(),
        JsonValue::Array(items) => format!("[…]  {} items", items.len()),
        JsonValue::Object(fields) => format!("{{…}}  {} keys", fields.len()),
        scalar => scalar.to_string(),
    };
    nodes.push(Node {
        member,
        parent,
        depth,
        end: index + 1,
        label: format!("{name}: {preview}"),
        open: depth == 0,
    });
    match value {
        JsonValue::Array(items) => {
            for (child, value) in items.iter().enumerate() {
                flatten(nodes, value, Member::Index(child), Some(index), depth + 1);
            }
        }
        JsonValue::Object(fields) => {
            for (key, value) in fields {
                flatten(
                    nodes,
                    value,
                    Member::Key(key.clone()),
                    Some(index),
                    depth + 1,
                );
            }
        }
        _ => (),
    }
    nodes[index].end = nodes.len();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selected_member_copies_path_and_the_full_subtree() {
        let value = sift_core::body::bounded_json(
            r#"{"order":{"line.items":[{"id":184467440737095516161}]}}"#,
        )
        .expect("valid fixture");
        let mut tree = JsonTree::new(value);
        tree.selected = 3;
        assert_eq!(tree.path(), r#"$.order["line.items"][0]"#);
        assert_eq!(
            tree.selected_value().to_string(),
            r#"{"id":184467440737095516161}"#
        );
        tree.selected = 4;
        assert_eq!(tree.path(), r#"$.order["line.items"][0].id"#);
        assert_eq!(tree.selected_value().to_string(), "184467440737095516161");
    }
}
