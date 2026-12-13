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
    result: Option<Result<PreviewResult, String>>,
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
            if ui.add_enabled(!use_pinned || pinned.is_some(), egui::Button::new("Run filter")).clicked() {
                self.result = Some(self.evaluate(filter, types, use_pinned, pinned.as_deref()));
            }
            if let Some(result) = &self.result {
                match result {
                    Ok(result) => {
                        ui.strong(if result.matches { "Last dry run: Match" } else { "Last dry run: No match" });
                        ui.label(&result.explanation);
                    }
                    Err(error) => { ui.colored_label(ui.visuals().error_fg_color, error); }
                }
            }
            ui.weak("Supports typed comparisons, EXISTS, IS NULL, IN, LIKE and AND / OR / NOT. Broker-assigned fields and the full SQL dialect are outside this preview.");
        });
    }

    fn evaluate(
        &self,
        filter: &RuleFilter,
        types: &[CorrelationPropertyType],
        use_pinned: bool,
        pinned: Option<&PinnedSample>,
    ) -> Result<PreviewResult, String> {
        PreparedFilter::check_input_size(filter).map_err(|error| error.to_string())?;
        let mut filter = filter.clone();
        validate_rule_filter(&mut filter, types)?;
        let prepared = PreparedFilter::new(&filter).map_err(|error| error.to_string())?;
        if use_pinned {
            let sample = pinned.ok_or("Pin a message first.")?;
            let sample = sample.metadata.as_ref().map_err(ToString::to_string)?;
            prepared.preview(sample).map_err(|error| error.to_string())
        } else {
            let sample = self.composed.build()?;
            prepared
                .preview(&FilterSample::from(&sample))
                .map_err(|error| error.to_string())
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
