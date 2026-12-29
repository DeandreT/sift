//! Detached read-only window. Work owns a cheap snapshot, not the selected message.

use super::{Find, SyntaxLanguage, payload_text};
use crate::ui::payload_find::Hit;
use sift_core::payload_layers::{Layers, MAX_BYTES, Matches, Step};
use std::sync::mpsc::{self, Receiver, TryRecvError};

enum Update {
    Layer(Layers),
    Nodes(Matches),
}

type Result = std::result::Result<Update, &'static str>;

#[derive(Default)]
pub(in crate::ui) struct Explorer {
    stack: Option<Layers>,
    pending: Option<Receiver<Result>>,
    error: Option<&'static str>,
    name: String,
    results: Option<Matches>,
    index: usize,
    page: usize,
    hex: bool,
    reset: bool,
    find: Find,
}

impl std::fmt::Debug for Explorer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Explorer")
            .field("layers", &self.stack)
            .finish_non_exhaustive()
    }
}

impl Explorer {
    fn start(&mut self, work: impl FnOnce() -> Result + Send + 'static) {
        self.error = None;
        self.results = None;
        let (tx, rx) = mpsc::channel();
        self.pending = Some(rx);
        std::thread::spawn(move || {
            let _ = tx.send(work());
        });
    }

    fn poll(&mut self) {
        let Some(rx) = &self.pending else {
            return;
        };
        match rx.try_recv() {
            Ok(Ok(Update::Layer(stack))) => self.replace(stack),
            Ok(Ok(Update::Nodes(matches))) => {
                self.index = 0;
                self.results = Some(matches);
            }
            Ok(Err(reason)) => self.error = Some(reason),
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => self.error = Some("Inspection interrupted."),
        }
        self.pending = None;
    }

    fn replace(&mut self, stack: Layers) {
        self.hex =
            stack.text().is_none() || stack.info().last().is_some_and(|i| i.kind == "binary");
        self.stack = Some(stack);
        self.results = None;
        self.error = None;
        self.reset_page();
    }

    fn reset_page(&mut self) {
        self.page = 0;
        self.reset = true;
        self.find.reset();
    }

    pub(in crate::ui) fn show(&mut self, ui: &mut egui::Ui, bytes: &[u8]) {
        let active = self.pending.is_some() || self.stack.is_some() || self.error.is_some();
        let clicked = ui
            .add_enabled(
                !active && bytes.len() <= MAX_BYTES,
                egui::Button::new("Layers & nodes"),
            )
            .on_hover_text("Inspect exact original bytes, decode steps and JSON/XML locations")
            .on_disabled_hover_text(
                "Already open or over 4 MiB. Use Text or Hex for larger messages.",
            )
            .clicked();
        if clicked {
            let source = bytes.to_vec();
            self.start(move || Layers::original(source).map(Update::Layer));
        } else if !active {
            return;
        }
        self.poll();
        let mut open = true;
        egui::Window::new("Layers & nodes")
            .id(ui.id().with("layer-window"))
            .open(&mut open)
            .default_size([640.0, 520.0])
            .collapsible(false)
            .show(ui.ctx(), |ui| {
                ui.weak("Read only · up to 3 steps · 4 MiB each · select an earlier layer to undo");
                if self.pending.is_some() {
                    ui.spinner();
                    return;
                }
                if let Some(reason) = self.error {
                    ui.label(reason);
                }
                if let Some(stack) = self.stack.clone() {
                    self.controls(ui, stack);
                }
            });
        if !open {
            *self = Self::default();
        }
    }

    fn controls(&mut self, ui: &mut egui::Ui, mut stack: Layers) {
        let mut select = None;
        ui.horizontal_wrapped(|ui| {
            let count = stack.info().count();
            for (i, info) in stack.info().enumerate() {
                let label = format!("{} · {} · {} B", info.source, info.kind, info.bytes);
                if ui.selectable_label(i + 1 == count, label).clicked() {
                    select = Some(i);
                }
            }
        });
        if let Some(i) = select {
            stack.select(i);
            self.replace(stack);
            return;
        }
        ui.horizontal_wrapped(|ui| {
            for (label, step) in [
                ("Decode Base64", Step::Base64),
                ("Inflate gzip", Step::Gzip),
            ] {
                if ui.button(label).clicked() {
                    let mut next = stack.clone();
                    self.start(move || {
                        next.decode(step)?;
                        Ok(Update::Layer(next))
                    });
                }
            }
            if ui
                .add_enabled(
                    stack.text().is_some(),
                    egui::Checkbox::new(&mut self.hex, "Hex"),
                )
                .changed()
            {
                self.reset_page();
            }
        });
        let jump = self.nodes(ui, &stack);
        let reset = std::mem::take(&mut self.reset);
        if !self.hex
            && let Some(text) = stack.text()
        {
            payload_text::show_text(
                ui,
                (text, "Raw layer"),
                SyntaxLanguage::Plain,
                &mut self.page,
                &self.find,
                jump,
                reset,
            );
        } else {
            payload_text::show_hex(
                ui,
                (stack.bytes(), "Layer hex"),
                &mut self.page,
                &self.find,
                None,
                reset,
            );
        }
    }

    fn nodes(&mut self, ui: &mut egui::Ui, stack: &Layers) -> Option<Hit> {
        ui.horizontal_wrapped(|ui| {
            ui.label("Exact JSON key or XML local name");
            if ui
                .add(egui::TextEdit::singleline(&mut self.name).char_limit(256))
                .changed()
            {
                self.results = None;
            }
            if ui.button("Locate").clicked() {
                let name = self.name.clone();
                let source = stack.clone();
                self.start(move || source.locate(&name).map(Update::Nodes));
            }
        });
        let results = self.results.as_ref()?;
        if results.hits.is_empty() {
            ui.label("No matching nodes.");
            return None;
        }
        let jump = ui
            .horizontal_wrapped(|ui| {
                let count = results.hits.len();
                if ui.button("Previous node").clicked() {
                    self.index = (self.index + count - 1) % count;
                }
                if ui.button("Next node").clicked() {
                    self.index = (self.index + 1) % count;
                }
                ui.label(format!("{} of {count}", self.index + 1));
                if results.capped {
                    ui.weak("First 64 matches only");
                }
                ui.button("Jump to text").clicked()
            })
            .inner;
        let hit = &results.hits[self.index];
        ui.monospace(format!(
            "{} · page {} · byte {}",
            hit.path, hit.page, hit.byte
        ));
        ui.monospace(&hit.context);
        if jump {
            self.hex = false;
            Some(Hit {
                region: 0,
                bytes: hit.byte..hit.byte,
            })
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Explorer, Layers, Step};

    #[test]
    fn switching_back_resets_navigation_and_restores_original_bytes() {
        let bytes = b"eyJhIjoxfQ==\n";
        let mut stack = Layers::original(bytes.to_vec()).expect("original");
        stack.decode(Step::Base64).expect("decoded");
        let mut window = Explorer::default();
        window.replace(stack.clone());
        window.results = Some(stack.locate("a").expect("node"));
        window.page = 42;
        stack.select(0);
        window.replace(stack);
        assert_eq!(window.page, 0);
        assert!(window.results.is_none());
        assert_eq!(window.stack.expect("original").bytes(), bytes);
    }
}
