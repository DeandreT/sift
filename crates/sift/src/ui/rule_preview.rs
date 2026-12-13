//! The local-only dry run shared by rule creation and editing.

use std::sync::Arc;

use sift_backend::{MessageSource, NamespaceId};
use sift_core::message::{OutboundMessage, SiftMessage};
use sift_mgmt::{
    CorrelationPropertyType, RuleFilter,
    rule_preview::{FilterSample, PreparedFilter, PreviewResult},
};

use super::{edit_dialog::validate_rule_filter, send_dialog::property_editor};
use property_editor::PropertyDraft;

#[derive(Debug)]
struct PinnedSample {
    ns: NamespaceId,
    source: MessageSource,
    sequence: i64,
    metadata: Result<FilterSample<'static>, sift_mgmt::rule_preview::PreviewError>,
}

fn pin_id() -> egui::Id {
    egui::Id::new("rule-preview-sample")
}

pub(super) fn pin_button(
    ui: &mut egui::Ui,
    ns: NamespaceId,
    source: &MessageSource,
    message: &SiftMessage,
) {
    let active = ui
        .data(|data| data.get_temp::<Arc<PinnedSample>>(pin_id()))
        .is_some_and(|pin| {
            pin.ns == ns && pin.source == *source && pin.sequence == message.sequence_number
        });
    let label = if active {
        "Unpin rule sample"
    } else {
        "Pin for rule dry-run"
    };
    if ui
        .small_button(label)
        .on_hover_text("Use this message's properties in the rule editor. The body is not copied.")
        .clicked()
    {
        ui.data_mut(|data| {
            if active {
                data.remove::<Arc<PinnedSample>>(pin_id());
            } else {
                data.insert_temp(
                    pin_id(),
                    Arc::new(PinnedSample {
                        ns,
                        source: source.clone(),
                        sequence: message.sequence_number,
                        metadata: FilterSample::from(message).snapshot(),
                    }),
                );
            }
        });
    }
}

#[derive(Default, Debug)]
pub(super) struct RulePreview {
    use_pinned: Option<bool>,
    composed: ComposedSample,
    result: Option<Result<PreviewResults, String>>,
}

#[derive(Debug)]
struct PreviewResults {
    saved: Option<Result<PreviewResult, String>>,
    draft: Result<PreviewResult, String>,
}

impl PreviewResults {
    fn evaluate(
        sample: &FilterSample<'_>,
        saved: Option<&RuleFilter>,
        draft: &RuleFilter,
        types: &[CorrelationPropertyType],
    ) -> Self {
        let evaluate_draft = || {
            PreparedFilter::check_input_size(draft).map_err(|error| error.to_string())?;
            let mut draft = draft.clone();
            validate_rule_filter(&mut draft, types)?;
            evaluate_filter(&draft, sample)
        };
        Self {
            saved: saved.map(|filter| evaluate_filter(filter, sample)),
            draft: evaluate_draft(),
        }
    }
}

fn evaluate_filter(
    filter: &RuleFilter,
    sample: &FilterSample<'_>,
) -> Result<PreviewResult, String> {
    PreparedFilter::new(filter)
        .and_then(|filter| filter.preview(sample))
        .map_err(|error| error.to_string())
}

fn show_result(ui: &mut egui::Ui, label: &str, result: &Result<PreviewResult, String>) {
    match result {
        Ok(result) => {
            let verdict = if result.matches { "Match" } else { "No match" };
            ui.strong(format!("{label}: {verdict}"));
            ui.label(&result.explanation);
        }
        Err(error) => {
            ui.strong(format!("{label}: Unavailable"));
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
    }
}

impl RulePreview {
    pub fn clear(&mut self) {
        self.result = None;
    }

    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        ns: NamespaceId,
        filter: &RuleFilter,
        types: &[CorrelationPropertyType],
        saved: Option<&RuleFilter>,
    ) {
        egui::CollapsingHeader::new("Dry run filter").show(ui, |ui| {
            ui.weak("Local preview of the filter only. No rule is saved, no action is run, and no message is sent.");
            let pinned = ui.data(|data| data.get_temp::<Arc<PinnedSample>>(pin_id()))
                .filter(|pin| pin.ns == ns);
            let mut use_pinned = self.use_pinned.unwrap_or(pinned.is_some());
            ui.horizontal(|ui| {
                ui.add_enabled_ui(pinned.is_some(), |ui| {
                    if ui.selectable_value(&mut use_pinned, true, "Pinned message").changed() {
                        self.clear();
                    }
                });
                if ui.selectable_value(&mut use_pinned, false, "Compose sample").changed() {
                    self.clear();
                }
            });
            self.use_pinned = Some(use_pinned);
            if use_pinned {
                if let Some(pin) = &pinned {
                    ui.label(format!("{} · sequence #{}", pin.source, pin.sequence));
                } else {
                    ui.weak("Pin a message in the message inspector to use its properties here.");
                }
            } else {
                if self.composed.show(ui) {
                    self.clear();
                }
                if pinned.is_none() {
                    ui.weak("Or pin a message in the message inspector.");
                }
            }
            let run_label = if saved.is_some() { "Run both filters" } else { "Run filter" };
            if ui.add_enabled(!use_pinned || pinned.is_some(), egui::Button::new(run_label)).clicked() {
                self.result = Some(self.evaluate(saved, filter, types, use_pinned, pinned.as_deref()));
            }
            if let Some(result) = &self.result {
                match result {
                    Ok(result) => {
                        if let Some(saved) = &result.saved {
                            show_result(ui, "Saved filter", saved);
                            show_result(ui, "Draft filter", &result.draft);
                        } else {
                            show_result(ui, "Last dry run", &result.draft);
                        }
                    }
                    Err(error) => {
                        ui.strong("Dry run unavailable");
                        ui.colored_label(ui.visuals().error_fg_color, error);
                    }
                }
            }
            ui.weak("Supports typed comparisons, EXISTS, IS NULL, IN, LIKE and AND / OR / NOT. Broker-assigned fields and the full SQL dialect are outside this preview.");
        });
    }

    fn evaluate(
        &self,
        saved: Option<&RuleFilter>,
        filter: &RuleFilter,
        types: &[CorrelationPropertyType],
        use_pinned: bool,
        pinned: Option<&PinnedSample>,
    ) -> Result<PreviewResults, String> {
        if use_pinned {
            let sample = pinned.ok_or("Pin a message first.")?;
            let sample = sample.metadata.as_ref().map_err(ToString::to_string)?;
            Ok(PreviewResults::evaluate(sample, saved, filter, types))
        } else {
            let sample = self.composed.build()?;
            Ok(PreviewResults::evaluate(
                &FilterSample::from(&sample),
                saved,
                filter,
                types,
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sift_core::message::PropertyValue;

    #[test]
    fn comparison_uses_the_same_sample_and_keeps_numeric_types_distinct() {
        let saved = RuleFilter::Sql {
            expression: "sys.Label = 'order.paid'".into(),
        };
        let mut draft = RuleFilter::empty_correlation();
        let RuleFilter::Correlation {
            subject,
            properties,
            ..
        } = &mut draft
        else {
            unreachable!();
        };
        *subject = Some("order.paid".into());
        properties.push(("schemaVersion".into(), "3".into()));

        for (value, draft_matches) in [
            (PropertyValue::String("3".into()), false),
            (PropertyValue::Int(3), true),
        ] {
            let message = OutboundMessage {
                subject: Some("order.paid".into()),
                application_properties: vec![("schemaVersion".into(), value)],
                ..OutboundMessage::default()
            };
            let sample = FilterSample::from(&message);
            let results = PreviewResults::evaluate(
                &sample,
                Some(&saved),
                &draft,
                &[CorrelationPropertyType::Int],
            );
            assert!(
                results
                    .saved
                    .expect("saved result")
                    .expect("valid SQL")
                    .matches
            );
            assert_eq!(
                results.draft.expect("valid Correlation").matches,
                draft_matches
            );
        }
    }
}

const SAMPLE_FIELDS: [&str; 9] = [
    "Correlation id",
    "Message id",
    "To",
    "Reply to",
    "Subject / Label",
    "Session id",
    "Reply-to session id",
    "Content type",
    "Partition key",
];

#[derive(Default, Debug)]
struct ComposedSample {
    system: [String; SAMPLE_FIELDS.len()],
    application: Vec<PropertyDraft>,
}

impl ComposedSample {
    fn show(&mut self, ui: &mut egui::Ui) -> bool {
        let mut changed = false;
        egui::CollapsingHeader::new("Sample system properties (strings)").show(ui, |ui| {
            egui::Grid::new("sample-system-properties")
                .num_columns(2)
                .show(ui, |ui| {
                    for (label, value) in SAMPLE_FIELDS.into_iter().zip(&mut self.system) {
                        let label = ui.label(label);
                        changed |= ui
                            .add(
                                egui::TextEdit::singleline(value)
                                    .hint_text("unset (null)")
                                    .desired_width(f32::INFINITY),
                            )
                            .labelled_by(label.id)
                            .changed();
                        ui.end_row();
                    }
                });
        });
        changed | property_editor::show(ui, &mut self.application)
    }

    fn build(&self) -> Result<OutboundMessage, String> {
        if self.application.len() > 128 {
            return Err("Local preview limit: sample has too many properties.".into());
        }
        let mut bytes = self.system.iter().map(String::len).sum::<usize>();
        for row in &self.application {
            bytes = bytes.saturating_add(row.sample_input_size());
        }
        if bytes > 64 * 1024 {
            return Err("Local preview limit: sample metadata is too large.".into());
        }
        let [
            correlation_id,
            message_id,
            to,
            reply_to,
            subject,
            session_id,
            reply_to_session_id,
            content_type,
            partition_key,
        ] = self
            .system
            .each_ref()
            .map(|value| (!value.is_empty()).then(|| value.clone()));
        let application_properties = self
            .application
            .iter()
            .filter_map(|row| row.build_sample().transpose())
            .collect::<Result<_, _>>()?;
        let sample = OutboundMessage {
            correlation_id,
            message_id,
            to,
            reply_to,
            subject,
            session_id,
            reply_to_session_id,
            content_type,
            partition_key,
            application_properties,
            ..OutboundMessage::default()
        };
        sample.validate_properties_for_send()?;
        Ok(sample)
    }
}
