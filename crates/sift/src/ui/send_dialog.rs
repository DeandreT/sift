//! Compose-and-send dialog, also used prefilled for resend/resubmit.

use std::time::Duration;

use sift_backend::{EntityPath, NamespaceId};
use sift_core::config::ProfileEnvironment;
use sift_core::message::OutboundMessage;
use sift_core::message_batch::{BATCH_FILE_FORMATS, BatchPreflight, ImportedBatch};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

pub(super) mod property_editor;
pub use property_editor::PropertyDraft;
mod batch;
#[cfg(not(target_arch = "wasm32"))]
mod preset;
use batch::BatchPreview;

use crate::icons::{Icon, icon};
use crate::ui::{
    environment_badge,
    payload_text::{self, PagedEditor},
    syntax::{self, LanguageChoice, SyntaxLanguage},
};

#[derive(Debug)]
pub struct SendDialog {
    /// Namespace the message will be sent to.
    pub ns: NamespaceId,
    pub target: EntityPath,
    pub body: String,
    /// Original bytes when resending a non-text body verbatim.
    pub raw_bytes: Option<Vec<u8>>,
    pub message_id: String,
    pub subject: String,
    pub content_type: String,
    inferred_type: Option<String>,
    pub correlation_id: String,
    pub session_id: String,
    pub partition_key: Option<String>,
    pub reply_to_session_id: Option<String>,
    pub to: String,
    pub reply_to: String,
    /// Decimal seconds; empty = entity default.
    pub ttl_seconds: String,
    pub properties: Vec<PropertyDraft>,
    pub repeat: u32,
    /// Minutes from now to schedule delivery; empty/0 sends immediately.
    pub schedule_in_minutes: String,
    /// Absolute RFC 3339 time, saved with the message template.
    pub scheduled_enqueue_time: String,
    pub error: Option<String>,
    batch: Option<BatchPreview>,
    batch_only: bool,
    pub batch_loading: bool,
    pub language_choice: LanguageChoice,
    body_editor: Option<PagedEditor>,
    #[cfg(not(target_arch = "wasm32"))]
    preset: preset::State,
}

impl SendDialog {
    #[must_use]
    pub fn new(ns: NamespaceId, target: EntityPath) -> Self {
        Self {
            ns,
            target,
            body: String::new(),
            raw_bytes: None,
            message_id: String::new(),
            subject: String::new(),
            content_type: String::new(),
            inferred_type: None,
            correlation_id: String::new(),
            session_id: String::new(),
            partition_key: None,
            reply_to_session_id: None,
            to: String::new(),
            reply_to: String::new(),
            ttl_seconds: String::new(),
            properties: Vec::new(),
            repeat: 1,
            schedule_in_minutes: String::new(),
            scheduled_enqueue_time: String::new(),
            error: None,
            batch: None,
            batch_only: false,
            batch_loading: false,
            language_choice: LanguageChoice::Auto,
            body_editor: None,
            #[cfg(not(target_arch = "wasm32"))]
            preset: preset::State::default(),
        }
    }

    /// Open batch preflight for a new destination while a separate draft is parked.
    #[must_use]
    pub fn batch_only(ns: NamespaceId, target: EntityPath) -> Self {
        Self {
            batch_only: true,
            ..Self::new(ns, target)
        }
    }

    pub fn load_batch(&mut self, file_name: String, preflight: BatchPreflight) {
        self.batch_loading = false;
        self.error = None;
        self.batch = Some(BatchPreview::new(file_name, preflight));
    }

    #[must_use]
    pub fn reviewable_batch(&self) -> Option<&ImportedBatch> {
        match &self.batch.as_ref()?.preflight {
            BatchPreflight::Ready(batch) if !self.batch_loading => Some(batch),
            _ => None,
        }
    }

    pub fn take_reviewable_batch(&mut self) -> Option<(String, ImportedBatch)> {
        self.reviewable_batch()?;
        match self.batch.take()? {
            BatchPreview {
                file_name,
                preflight: BatchPreflight::Ready(batch),
                ..
            } => Some((file_name, batch)),
            _ => None,
        }
    }

    /// When set, delivery is scheduled this many minutes from now. Returns an
    /// error string if the field is present but not a positive number.
    pub fn schedule_minutes(&self) -> Result<Option<i64>, String> {
        match self.schedule_in_minutes.trim() {
            "" | "0" => Ok(None),
            _ if !self.scheduled_enqueue_time.trim().is_empty() => {
                Err("Set either a schedule delay or an enqueue time.".into())
            }
            text => text
                .parse::<i64>()
                .ok()
                .filter(|m| *m > 0)
                .map(Some)
                .ok_or_else(|| "Schedule must be a positive number of minutes.".to_owned()),
        }
    }

    #[must_use]
    pub fn prefilled(ns: NamespaceId, target: EntityPath, from: OutboundMessage) -> Self {
        let mut dialog = Self::new(ns, target);
        dialog.load_message(OutboundMessage {
            message_id: None,
            ..from
        });
        dialog
    }

    /// Replace every editable message field from an imported template.
    pub fn load_message(&mut self, from: OutboundMessage) {
        #[cfg(not(target_arch = "wasm32"))]
        self.set_payload_name(None);
        self.body_editor = None;
        self.language_choice = LanguageChoice::Auto;
        self.body = from.body;
        self.raw_bytes = from.raw_bytes;
        self.message_id = from.message_id.unwrap_or_default();
        self.subject = from.subject.unwrap_or_default();
        self.inferred_type = None;
        self.content_type = from.content_type.unwrap_or_default();
        self.correlation_id = from.correlation_id.unwrap_or_default();
        self.session_id = from.session_id.unwrap_or_default();
        self.partition_key = from.partition_key;
        self.reply_to_session_id = from.reply_to_session_id;
        self.scheduled_enqueue_time = from
            .scheduled_enqueue_time
            .map(|time| time.format(&Rfc3339).unwrap_or_else(|_| time.to_string()))
            .unwrap_or_default();
        self.to = from.to.unwrap_or_default();
        self.reply_to = from.reply_to.unwrap_or_default();
        self.ttl_seconds = from.time_to_live.map(format_ttl).unwrap_or_default();
        self.properties = from
            .application_properties
            .into_iter()
            .map(PropertyDraft::from)
            .collect();
        self.repeat = 1;
        self.schedule_in_minutes.clear();
        self.error = None;
    }

    /// Replace only the payload, retaining the other composed properties.
    pub fn load_payload(&mut self, bytes: Vec<u8>) {
        #[cfg(not(target_arch = "wasm32"))]
        self.set_payload_name(None);
        self.body_editor = None;
        self.language_choice = LanguageChoice::Auto;
        let draft = sift_core::send_preset::payload_draft(bytes);
        self.body = draft.body;
        self.raw_bytes = draft.raw_bytes;
        if self.content_type.is_empty() || self.inferred_type.as_ref() == Some(&self.content_type) {
            self.content_type = draft.content_type.unwrap_or_default();
            self.inferred_type = Some(self.content_type.clone());
        } else {
            self.inferred_type = None;
        }
        self.error = None;
    }

    /// Auto-detected syntax language based on `content_type` and `body`.
    #[must_use]
    pub fn detected_language(&self) -> SyntaxLanguage {
        let content_type =
            (!self.content_type.trim().is_empty()).then_some(self.content_type.as_str());
        syntax::detect_language(None, content_type, &self.body)
    }

    /// Effective syntax language after applying the user's dropdown choice.
    #[must_use]
    pub fn effective_language(&self) -> SyntaxLanguage {
        self.language_choice.resolve(self.detected_language())
    }

    /// One-click bounded pretty-print for JSON or XML composer bodies.
    pub fn format_body(&mut self) -> Result<(), String> {
        if self.raw_bytes.is_some() {
            let msg = "Discard raw bytes to format as text.".to_owned();
            self.error = Some(msg.clone());
            return Err(msg);
        }
        let trimmed = self.body.trim_start_matches('\u{feff}').trim_start();
        if trimmed.is_empty() {
            let msg = "Nothing to format.".to_owned();
            self.error = Some(msg.clone());
            return Err(msg);
        }
        let target = match self.effective_language() {
            SyntaxLanguage::Json => Some(SyntaxLanguage::Json),
            SyntaxLanguage::Xml => Some(SyntaxLanguage::Xml),
            _ if trimmed.starts_with('<') => Some(SyntaxLanguage::Xml),
            _ if trimmed.starts_with(['{', '[']) => Some(SyntaxLanguage::Json),
            _ => None,
        };
        let formatted = match target {
            Some(SyntaxLanguage::Xml) => sift_core::body::pretty_xml(&self.body)
                .map_err(|err| format!("Format XML failed: {}.", err.label())),
            Some(SyntaxLanguage::Json) => sift_core::body::pretty_json(&self.body)
                .map_err(|err| format!("Format JSON failed: {}.", err.label())),
            _ => Err("Format supports valid JSON or XML payloads up to 32 KiB.".to_owned()),
        };
        match formatted {
            Ok(pretty) => {
                self.body = pretty;
                self.body_editor = None;
                self.error = None;
                Ok(())
            }
            Err(msg) => {
                self.error = Some(msg.clone());
                Err(msg)
            }
        }
    }

    /// Validate one outbound message; sets `error` on failure.
    pub fn build_message(&mut self) -> Option<OutboundMessage> {
        let result = self.compose();
        self.error = result.as_ref().err().cloned();
        result.ok()
    }

    fn compose(&self) -> Result<OutboundMessage, String> {
        let ttl = match self.ttl_seconds.trim() {
            "" => None,
            text => Some(parse_ttl(text).ok_or_else(|| {
                "TTL must be positive seconds with at most three decimal places.".to_owned()
            })?),
        };
        let scheduled_enqueue_time = match self.scheduled_enqueue_time.trim() {
            "" => None,
            text => Some(OffsetDateTime::parse(text, &Rfc3339).map_err(|_| {
                "Enter scheduled enqueue time as RFC 3339, e.g. 2027-01-15T14:30:00Z.".to_owned()
            })?),
        };
        let non_empty = |s: &str| {
            #[cfg(not(target_arch = "wasm32"))]
            if self.has_preset() {
                return (!s.is_empty()).then(|| s.to_owned());
            }
            let t = s.trim();
            (!t.is_empty()).then(|| t.to_owned())
        };
        let session_id = if !self.session_id.is_empty()
            && self.partition_key.as_deref() == Some(self.session_id.as_str())
        {
            Some(self.session_id.clone())
        } else {
            non_empty(&self.session_id)
        };

        let application_properties = self
            .properties
            .iter()
            .filter_map(|row| row.build().transpose())
            .collect::<Result<_, _>>()?;
        Ok(OutboundMessage {
            body: self.body.clone(),
            raw_bytes: self.raw_bytes.clone(),
            message_id: non_empty(&self.message_id),
            subject: non_empty(&self.subject),
            content_type: non_empty(&self.content_type),
            correlation_id: non_empty(&self.correlation_id),
            session_id,
            partition_key: self.partition_key.clone(),
            reply_to_session_id: self.reply_to_session_id.clone(),
            to: non_empty(&self.to),
            reply_to: non_empty(&self.reply_to),
            scheduled_enqueue_time,
            time_to_live: ttl,
            application_properties,
        })
    }

    /// Validate into `repeat` outbound messages; sets `error` on failure.
    pub fn build(&mut self) -> Option<Vec<OutboundMessage>> {
        #[cfg(not(target_arch = "wasm32"))]
        if self.preset.active() {
            return self.reviewed_message();
        }
        let repeat = self.repeat as usize;
        let message = self.build_message()?;
        if let Err(error) = message.validate_properties_for_send() {
            self.error = Some(error);
            return None;
        }
        Some(vec![message; repeat])
    }
}

fn field(ui: &mut egui::Ui, label: &str, value: &mut String, hint: &str) -> egui::Response {
    ui.label(label);
    ui.add(
        egui::TextEdit::singleline(value)
            .hint_text(hint)
            .desired_width(160.0),
    )
}

fn optional_field(ui: &mut egui::Ui, label: &str, value: &mut Option<String>) {
    let was_present = value.is_some();
    let mut text = value.take().unwrap_or_default();
    let response = field(ui, label, &mut text, "");
    if !text.is_empty() || (was_present && !response.changed()) {
        // The field can be absent or explicitly empty in an imported template.
        *value = Some(text);
    }
}

fn format_ttl(ttl: Duration) -> String {
    let secs = ttl.as_secs();
    let nanos = ttl.subsec_nanos();
    if nanos == 0 {
        secs.to_string()
    } else {
        format!("{secs}.{nanos:09}")
            .trim_end_matches('0')
            .to_owned()
    }
}

fn parse_ttl(text: &str) -> Option<Duration> {
    let ttl = if let Some((whole, fraction)) = text.split_once('.') {
        // The Service Bus AMQP header represents TTL in milliseconds.
        // Parse decimal digits as integers so no rounding occurs.
        let digits = match fraction.len() {
            1..=3 if fraction.bytes().all(|byte| byte.is_ascii_digit()) => {
                u32::try_from(fraction.len()).ok()?
            }
            _ => return None,
        };
        let seconds = if whole.is_empty() {
            0
        } else {
            whole.parse().ok()?
        };
        let nanos = fraction.parse::<u32>().ok()? * 10_u32.pow(9 - digits);
        Duration::new(seconds, nanos)
    } else {
        Duration::from_secs(text.parse().ok()?)
    };
    (!ttl.is_zero()).then_some(ttl)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendAction {
    Send,
    LoadBatch,
    ReviewBatch,
    LoadPayload,
    LoadTemplate,
    SaveTemplate,
    SetAside,
    ReopenDraft,
    Close,
}

#[allow(clippy::too_many_lines)] // a form with many fields; splitting adds indirection
pub fn show(
    ctx: &egui::Context,
    dialog: &mut SendDialog,
    environment: Option<ProfileEnvironment>,
) -> Option<SendAction> {
    let mut action = None;

    let modal = egui::Modal::new(egui::Id::new("send-message")).show(ctx, |ui| {
        ui.set_width(560.0);
        #[cfg(not(target_arch = "wasm32"))]
        if dialog.show_review(ui, &mut action) {
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        let active = dialog.preset.active();
        #[cfg(target_arch = "wasm32")]
        let active = false;
        ui.horizontal(|ui| {
            environment_badge::badge(ui, environment);
            if active {
                ui.heading("Preset draft");
            } else {
                ui.heading(format!(
                    "Send to {} '{}'",
                    dialog.target.kind(),
                    dialog.target
                ));
            }
            if !active && dialog.batch.is_none() && !dialog.batch_loading {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .button("Open batch…")
                        .on_hover_text(BATCH_FILE_FORMATS)
                        .clicked()
                    {
                        action = Some(SendAction::LoadBatch);
                    }
                    if !dialog.batch_only {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new("JSONL / JSON · CSV display only").weak(),
                            )
                            .truncate(),
                        );
                    }
                });
            }
        });
        ui.add_space(8.0);
        if dialog.batch_only || dialog.batch_loading || dialog.batch.is_some() {
            batch::show(ui, dialog, &mut action);
            return;
        }

        #[cfg(not(target_arch = "wasm32"))]
        {
            dialog.preset_picker(ui);
            if dialog.has_preset()
                && let Err(error) = dialog.check_draft_size()
            {
                ui.colored_label(ui.visuals().error_fg_color, error);
                ui.label("Remove the preset to edit this draft or load a smaller payload.");
                if ui.button("Cancel").clicked() {
                    action = Some(SendAction::Close);
                }
                return;
            }
        }
        let detected = dialog.detected_language();
        let effective = dialog.language_choice.resolve(detected);

        ui.horizontal_wrapped(|ui| {
            if ui
                .button(format!("{} Open payload", icon(Icon::FolderOpen)))
                .clicked()
            {
                action = Some(SendAction::LoadPayload);
            }
            if ui
                .button(format!("{} Open template", icon(Icon::FileInput)))
                .clicked()
            {
                action = Some(SendAction::LoadTemplate);
            }
            if !active
                && ui
                    .button(format!("{} Save template", icon(Icon::Save)))
                    .clicked()
            {
                action = Some(SendAction::SaveTemplate);
            }
            if dialog.raw_bytes.is_none() {
                ui.separator();
                LanguageChoice::picker(
                    ui,
                    "composer-syntax-lang",
                    &mut dialog.language_choice,
                    detected,
                );
                let format_label = match effective {
                    SyntaxLanguage::Json => "Format JSON",
                    SyntaxLanguage::Xml => "Format XML",
                    _ => "Format",
                };
                let within_limit = dialog.body.len() <= sift_core::body::MAX_INLINE_TEXT_BYTES;
                let can_format = within_limit
                    && !dialog.body.trim().is_empty()
                    && (matches!(effective, SyntaxLanguage::Json | SyntaxLanguage::Xml)
                        || dialog.body.trim_start().starts_with(['{', '[', '<']));
                let button = ui.add_enabled(can_format, egui::Button::new(format_label));
                let button = if within_limit {
                    button.on_hover_text("Pretty-print JSON or XML body (up to 32 KiB)")
                } else {
                    button.on_disabled_hover_text("Body exceeds the 32 KiB formatting limit")
                };
                if button.clicked() {
                    let _ = dialog.format_body();
                }
            }
        });

        if dialog.raw_bytes.is_some() {
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("Resending the original body unchanged.").weak());
                if ui.small_button("Discard and edit as text").clicked() {
                    dialog.raw_bytes = None;
                }
            });
        } else {
            // Cap the editor height so a large payload scrolls in place
            // rather than growing the dialog off-screen.
            let max_body = (ctx.content_rect().height() * 0.4).clamp(140.0, 420.0);
            egui::ScrollArea::vertical()
                .id_salt("send-body")
                .max_height(max_body)
                .show(ui, |ui| {
                    let _ = payload_text::editor(
                        ui,
                        &mut dialog.body,
                        &mut dialog.body_editor,
                        effective,
                    );
                });
        }
        ui.add_space(8.0);

        egui::Grid::new("send-fields")
            .num_columns(4)
            .max_col_width(160.0)
            .spacing([8.0, 6.0])
            .show(ui, |ui| {
                field(ui, "Message id", &mut dialog.message_id, "auto");
                field(ui, "Subject", &mut dialog.subject, "");
                ui.end_row();
                if field(
                    ui,
                    "Content type",
                    &mut dialog.content_type,
                    "e.g. application/json",
                )
                .changed()
                {
                    dialog.inferred_type = None;
                }
                field(ui, "Correlation id", &mut dialog.correlation_id, "");
                ui.end_row();
                field(
                    ui,
                    "Session id",
                    &mut dialog.session_id,
                    "required for session entities",
                );
                field(ui, "TTL (s)", &mut dialog.ttl_seconds, "entity default");
                ui.end_row();
                field(ui, "To", &mut dialog.to, "optional address");
                field(ui, "Reply to", &mut dialog.reply_to, "optional address");
                ui.end_row();
                optional_field(ui, "Partition key", &mut dialog.partition_key);
                optional_field(ui, "Reply-to session", &mut dialog.reply_to_session_id);
                ui.end_row();
                field(
                    ui,
                    "Schedule (min)",
                    &mut dialog.schedule_in_minutes,
                    "send now if blank",
                );
                field(
                    ui,
                    "Enqueue at",
                    &mut dialog.scheduled_enqueue_time,
                    "RFC 3339 (UTC)",
                );
                ui.end_row();
            });

        ui.add_space(4.0);
        property_editor::show(ui, &mut dialog.properties);

        if let Some(error) = &dialog.error {
            ui.add_space(4.0);
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
        ui.add_space(12.0);

        ui.horizontal(|ui| {
            if active {
                #[cfg(not(target_arch = "wasm32"))]
                if ui.button("Review resolved values").clicked() {
                    dialog.review_preset();
                }
            } else if ui.button(format!("{} Send", icon(Icon::Send))).clicked() {
                action = Some(SendAction::Send);
            }
            ui.add(
                egui::DragValue::new(&mut dialog.repeat)
                    .range(1..=1000)
                    .prefix("copies: "),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Cancel").clicked() {
                    action = Some(SendAction::Close);
                }
                if ui.button("Set draft aside").clicked() {
                    action = Some(SendAction::SetAside);
                }
            });
        });
    });

    if modal.should_close() && action.is_none() {
        action = Some(SendAction::Close);
    }
    action
}

#[cfg(test)]
mod tests {
    use super::*;
    use sift_backend::EntityPath;

    fn dialog() -> SendDialog {
        SendDialog::new(NamespaceId::nil(), EntityPath::Queue("orders".to_owned()))
    }

    #[test]
    fn text_payload_keeps_original_bytes_and_infers_content_type() {
        let mut dialog = dialog();
        dialog.load_payload(br#"{"order":42}"#.to_vec());

        assert_eq!(dialog.body, r#"{"order":42}"#);
        assert!(dialog.raw_bytes.is_none());
        assert_eq!(dialog.content_type, "application/json");
        assert_eq!(
            dialog.build_message().unwrap().payload(),
            br#"{"order":42}"#
        );
    }

    #[test]
    fn binary_payload_is_retained_verbatim() {
        let bytes = vec![0, 1, 2, 0xff, 0xfe];
        let mut dialog = dialog();
        dialog.load_payload(bytes.clone());

        assert_eq!(dialog.body, "");
        assert_eq!(dialog.raw_bytes.as_deref(), Some(bytes.as_slice()));
        assert_eq!(dialog.build_message().unwrap().payload(), bytes);
    }

    #[test]
    fn loaded_message_populates_addressing_fields() {
        let mut dialog = dialog();
        dialog.load_message(OutboundMessage {
            body: "hello".to_owned(),
            message_id: Some("message-1".to_owned()),
            to: Some("orders".to_owned()),
            reply_to: Some("order-replies".to_owned()),
            ..OutboundMessage::default()
        });

        let message = dialog.build_message().unwrap();
        assert_eq!(message.message_id.as_deref(), Some("message-1"));
        assert_eq!(message.to.as_deref(), Some("orders"));
        assert_eq!(message.reply_to.as_deref(), Some("order-replies"));
    }

    #[test]
    fn composer_preserves_typed_and_raw_values_and_validates_outbound_edits() {
        use sift_core::message::{PropertyKind, PropertyValue};
        let mut dialog = dialog();
        dialog.properties = [
            (" enabled ", PropertyKind::Bool, "true"),
            ("count", PropertyKind::Int, "3"),
            ("text-flag", PropertyKind::String, "true"),
            ("text-count", PropertyKind::String, "3"),
            ("bytes", PropertyKind::Binary, "AID/"),
        ]
        .into_iter()
        .map(|(key, kind, text)| PropertyDraft::edited(key, kind, text))
        .collect();
        dialog.partition_key = Some("east".into());
        dialog.session_id = "east".into();
        dialog.reply_to_session_id = Some("reply ".into());
        dialog.scheduled_enqueue_time = "2027-01-15T14:30:25.123Z".into();
        let sent = dialog.build().unwrap().remove(0);
        assert_eq!(
            sent.application_properties,
            [
                ("enabled".into(), PropertyValue::Bool(true)),
                ("count".into(), PropertyValue::Int(3)),
                ("text-flag".into(), "true".into()),
                ("text-count".into(), "3".into()),
                ("bytes".into(), PropertyValue::Binary(vec![0, 128, 255])),
            ]
        );
        dialog.schedule_in_minutes = "5".into();
        assert!(dialog.schedule_minutes().is_err());
        dialog.partition_key = Some("different".into());
        assert!(dialog.build().is_none());
        dialog.partition_key = Some("east".into());
        dialog.properties[1] = PropertyDraft::edited("count", PropertyKind::Int, "3.5");
        assert!(dialog.build().is_none());
        dialog.load_message(OutboundMessage {
            raw_bytes: Some(vec![0, 255]),
            application_properties: vec![(
                "opaque".into(),
                PropertyValue::Described(vec![0, 0x53, 1, 0x40]),
            )],
            ..sent
        });
        assert_eq!(dialog.build_message().unwrap().payload(), [0, 255]);
        assert!(dialog.build().is_none());
        assert!(dialog.error.as_deref().unwrap().contains("lossless replay"));
    }

    #[test]
    fn fractional_ttl_survives_template_open_and_resend_prefill() {
        use sift_core::message_file::MessageFile;

        for (millis, expected) in [(500, "0.5"), (1500, "1.5"), (1234, "1.234"), (2000, "2")] {
            let ttl = Some(Duration::from_millis(millis));
            let message = OutboundMessage {
                time_to_live: ttl,
                ..OutboundMessage::default()
            };
            let json = MessageFile::from_outbound(&message).to_json().unwrap();
            let restored = MessageFile::from_json(&json)
                .unwrap()
                .to_outbound()
                .unwrap();
            let mut loaded = dialog();
            loaded.load_message(restored);
            assert_eq!(loaded.ttl_seconds, expected);
            assert_eq!(loaded.build_message().unwrap().time_to_live, ttl);

            let mut prefilled = SendDialog::prefilled(loaded.ns, loaded.target.clone(), message);
            assert_eq!(prefilled.ttl_seconds, expected);
            assert_eq!(prefilled.build_message().unwrap().time_to_live, ttl);
        }
    }

    #[test]
    fn ttl_input_rejects_values_the_broker_would_truncate() {
        let mut dialog = dialog();
        dialog.ttl_seconds = ".075".into();
        assert_eq!(
            dialog.build_message().unwrap().time_to_live,
            Some(Duration::from_millis(75))
        );
        for invalid in ["1.0001", "0", "0.000", "-0.5", "1..5"] {
            dialog.ttl_seconds = invalid.into();
            assert!(dialog.build_message().is_none());
            assert!(
                dialog
                    .error
                    .as_deref()
                    .is_some_and(|error| error.contains("decimal places"))
            );
        }
    }

    #[test]
    fn format_body_pretty_prints_json_and_xml_and_rejects_invalid_or_oversized() {
        let mut d = dialog();
        d.body = r#"{"order":42,"items":["a","b"]}"#.into();
        d.format_body().expect("valid JSON formats");
        assert!(d.body.contains("\"order\": 42"));
        assert!(d.body.contains('\n'));
        assert!(d.error.is_none());

        d.body = r#"<order id="42"><item>sku-1</item></order>"#.into();
        d.format_body().expect("valid XML formats");
        assert_eq!(d.body, "<order id=\"42\">\n  <item>sku-1</item>\n</order>");
        assert!(d.error.is_none());

        d.body = r#"{"broken":"#.into();
        assert!(d.format_body().is_err());
        assert_eq!(
            d.body, r#"{"broken":"#,
            "invalid input must remain untouched"
        );
        assert!(
            d.error
                .as_deref()
                .is_some_and(|e| e.contains("Format JSON failed"))
        );

        d.body = format!(
            "<root>{}</root>",
            "x".repeat(sift_core::body::MAX_INLINE_TEXT_BYTES)
        );
        assert!(d.format_body().is_err());
        assert!(d.error.as_deref().is_some_and(|e| e.contains("32 KiB")));
    }

    #[test]
    fn large_json_import_renders_bounded_pages_and_sends_and_exports_every_byte() {
        use sift_core::body::MAX_INLINE_TEXT_BYTES;
        use sift_core::message_file::MessageFile;
        use std::time::Instant;

        let original = format!("{{\"data\":\"{}\"}}", "x".repeat(1_400_000)).into_bytes();
        let mut dialog = dialog();
        let imported_at = Instant::now();
        dialog.load_payload(original.clone());
        let import_elapsed = imported_at.elapsed();
        assert_eq!(dialog.content_type, "application/json");
        let ctx = egui::Context::default();
        crate::icons::install(&ctx);
        let rendered_at = Instant::now();
        for frame in 0..20 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1000.0, 900.0),
                )),
                ..Default::default()
            };
            let _ = ctx.run_ui(input, |ui| {
                let _ = show(ui.ctx(), &mut dialog, None);
            });
            assert!(
                dialog
                    .body_editor
                    .as_ref()
                    .expect("large body is paged")
                    .visible_bytes()
                    <= MAX_INLINE_TEXT_BYTES
            );
            assert_eq!(
                dialog.body.len(),
                original.len(),
                "frame {frame} must preserve the full body"
            );
        }
        let render_elapsed = rendered_at.elapsed();
        let message = dialog.build_message().expect("valid message");
        assert_eq!(message.payload(), original);
        let json = MessageFile::from_outbound(&message)
            .to_json()
            .expect("template JSON");
        let restored = MessageFile::from_json(&json)
            .expect("template parsed")
            .to_outbound()
            .expect("template message");
        assert_eq!(restored.payload(), original);
        eprintln!(
            "1.4 MB JSON: import {import_elapsed:?}, 20 bounded composer frames {render_elapsed:?}"
        );
    }
}
