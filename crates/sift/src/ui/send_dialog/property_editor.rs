use sift_core::message::{PropertyKind, PropertyValue};

use crate::icons::{Icon, icon};

#[derive(Debug, Default)]
pub struct PropertyDraft {
    key: String,
    imported: bool,
    kind: PropertyKind,
    text: String,
    raw: Option<PropertyValue>,
}

impl From<(String, PropertyValue)> for PropertyDraft {
    fn from((key, value): (String, PropertyValue)) -> Self {
        let kind = value.kind();
        let (text, raw) = if PropertyKind::EDITABLE.contains(&kind) {
            (value.text().into_owned(), None)
        } else {
            (String::new(), Some(value))
        };
        Self {
            key,
            imported: true,
            kind,
            text,
            raw,
        }
    }
}

impl PropertyDraft {
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn input_bytes(&self) -> usize {
        self.key.len() + self.text.len() + self.raw.as_ref().map_or(0, PropertyValue::stored_len)
    }

    pub(in crate::ui) fn build(&self) -> Result<Option<(String, PropertyValue)>, String> {
        let key = if self.imported {
            self.key.as_str()
        } else {
            self.key.trim()
        };
        if !self.imported && key.is_empty() {
            if self.kind == PropertyKind::String {
                return Ok(None);
            }
            return Err("Enter a name for the custom property.".into());
        }
        self.build_value(key).map(Some)
    }

    fn build_value(&self, key: &str) -> Result<(String, PropertyValue), String> {
        let value = self
            .raw
            .clone()
            .or_else(|| self.kind.parse(&self.text))
            .ok_or_else(|| {
                format!(
                    "Enter a valid {} value for custom property {key:?}.",
                    self.kind.label()
                )
            })?;
        Ok((key.to_owned(), value))
    }

    pub(in crate::ui) fn build_sample(&self) -> Result<Option<(String, PropertyValue)>, String> {
        if self.key.is_empty() {
            if self.kind == PropertyKind::String && self.text.is_empty() {
                return Ok(None);
            }
            return Err("Enter a name for the sample application property.".into());
        }
        self.build_value(&self.key).map(Some)
    }

    pub(in crate::ui) fn sample_input_size(&self) -> usize {
        self.key.len().saturating_add(self.text.len())
    }
}

#[cfg(test)]
impl PropertyDraft {
    pub(super) fn edited(key: &str, kind: PropertyKind, text: &str) -> Self {
        Self {
            key: key.into(),
            kind,
            text: text.into(),
            ..Self::default()
        }
    }
}

#[cfg(test)]
#[test]
fn dry_run_sample_keeps_the_exact_application_key() {
    let property = PropertyDraft::edited(" region ", PropertyKind::Int, "7");
    assert_eq!(
        property.build_sample().expect("composed sample property"),
        Some((" region ".to_owned(), PropertyValue::Int(7)))
    );
    assert_eq!(
        property.build().expect("send property"),
        Some(("region".to_owned(), PropertyValue::Int(7)))
    );
}

pub(in crate::ui) fn show(ui: &mut egui::Ui, properties: &mut Vec<PropertyDraft>) -> bool {
    ui.label(egui::RichText::new("Custom properties").weak());
    let mut remove = None;
    let mut changed = false;
    egui::ScrollArea::vertical()
        .id_salt("composer-properties")
        .max_height(136.0)
        .show(ui, |ui| {
            for (index, row) in properties.iter_mut().enumerate() {
                ui.push_id(index, |ui| {
                    ui.horizontal(|ui| {
                        changed |= ui.add(
                            egui::TextEdit::singleline(&mut row.key)
                                .hint_text("key")
                                .desired_width(148.0),
                        ).changed();
                        if row.raw.is_some() {
                            ui.label(row.kind.label()).on_hover_text(
                                "The original value is kept unchanged in templates.",
                            );
                        } else {
                            egui::ComboBox::from_id_salt("type")
                                .selected_text(row.kind.label())
                                .width(130.0)
                                .show_ui(ui, |ui| {
                                    for &kind in PropertyKind::EDITABLE {
                                        changed |= ui.selectable_value(&mut row.kind, kind, kind.label()).changed();
                                    }
                                });
                            if row.kind != PropertyKind::Null {
                                let hint = match row.kind {
                                    PropertyKind::Bool => "true or false",
                                    PropertyKind::Timestamp => "Unix milliseconds",
                                    PropertyKind::Binary => "base64",
                                    _ => "value",
                                };
                                let value = ui.add(
                                    egui::TextEdit::singleline(&mut row.text)
                                        .hint_text(hint)
                                        .desired_width(182.0),
                                );
                                changed |= value.changed();
                                if row.kind == PropertyKind::Binary {
                                    value.on_hover_text(
                                        "Azure Service Bus may reject binary application properties even when small.",
                                    );
                                }
                            }
                        }
                        if ui
                            .small_button(icon(Icon::X))
                            .on_hover_text("Remove property")
                            .clicked()
                        {
                            remove = Some(index);
                        }
                    });
                });
            }
        });
    if let Some(index) = remove {
        properties.remove(index);
        changed = true;
    }
    if ui.button("Add property").clicked() {
        properties.push(PropertyDraft::default());
        changed = true;
    }
    changed
}
