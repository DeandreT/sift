//! Native composer overlay. The editor holds only manual inputs. The review
//! owns a frozen message and never calls the resolver on repaint or submit.

mod library;

use sift_backend::{EntityPath, RequestId};
use sift_core::config::ProfileEnvironment;
use sift_core::message::OutboundMessage;
use sift_core::send_preset::{Preset, Resolution};
use sift_core::write_confirmation::{WriteEndpoint, authorize_apply, matches_typed_name};

use super::{SendAction, SendDialog};
use crate::state::Connection;

#[derive(Debug, Default)]
pub(super) struct State {
    selected: Option<Result<Preset, String>>,
    filename: Option<String>,
    profile: Option<Profile>,
    review: Option<Box<Resolution>>,
    confirmation: String,
    page: usize,
    saved: Option<Vec<Preset>>,
    remembered: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct Profile {
    name: String,
    generation: RequestId,
    environment: Option<ProfileEnvironment>,
    scope: Option<EntityPath>,
}

impl State {
    pub(super) fn active(&self) -> bool {
        self.selected.is_some()
    }

    fn reset_review(&mut self) {
        self.review = None;
        self.page = 0;
        self.confirmation.clear();
    }

    fn selected(&self) -> Option<&Preset> {
        self.selected.as_ref()?.as_ref().ok()
    }
}

impl SendDialog {
    pub(crate) fn has_preset(&self) -> bool {
        self.preset.active()
    }

    pub(super) fn set_payload_name(&mut self, filename: Option<&str>) {
        self.preset.reset_review();
        self.preset.filename = filename.map(str::to_owned);
    }

    pub(crate) fn open_payload_file(&mut self, filename: Option<&str>, bytes: Vec<u8>) {
        self.load_payload(bytes);
        self.set_payload_name(filename);
        if self.preset.active() {
            self.review_preset();
        }
    }

    pub(crate) fn sync_profile(&mut self, connection: Option<&Connection>) {
        let current = connection
            .filter(|conn| conn.profile_id == self.ns && conn.is_connected())
            .map(|conn| Profile {
                name: conn.name.clone(),
                generation: conn.generation,
                environment: conn.environment,
                scope: conn.scope.clone(),
            });
        if self.preset.profile != current {
            if self.preset.review.is_some() {
                self.error = Some("Connection changed. Review the preset again.".into());
                self.preset.reset_review();
            }
            self.preset.profile = current;
        }
    }

    pub(crate) fn send_target(&self) -> EntityPath {
        self.preset.selected().map_or_else(
            || self.target.clone(),
            |preset| preset.destination().scope().into(),
        )
    }

    pub(super) fn preset_picker(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_wrapped(|ui| {
            if ui.button("Apply preset…").clicked()
                && let Some(path) = rfd::FileDialog::new()
                    .set_title("Open send preset")
                    .add_filter("Sift send preset", &["json"])
                    .pick_file()
            {
                let result = std::fs::File::open(path)
                    .map_err(|_| "Could not open preset.".to_owned())
                    .and_then(Preset::read);
                self.select_preset(result);
            }
            self.library_controls(ui);
            if let Some(result) = &self.preset.selected {
                match result {
                    Ok(preset) => {
                        let target = self.send_target();
                        ui.label(format!("{} → {} {target}", preset.alias(), target.kind()));
                    }
                    Err(error) => {
                        ui.colored_label(ui.visuals().error_fg_color, error);
                    }
                }
                if ui.small_button("Remove preset").clicked() {
                    self.preset.selected = None;
                    self.error = None;
                }
            }
        });
        self.show_saved(ui);
    }

    pub(crate) fn select_preset(&mut self, result: Result<Preset, String>) {
        self.preset.selected = Some(result);
        self.preset.remembered = false;
        self.preset.reset_review();
        self.error = None;
    }

    pub(super) fn check_draft_size(&self) -> Result<(), String> {
        use sift_core::send_preset::{MAX_INPUT, MAX_METADATA, MAX_PROPERTIES, OVER_BUDGET};

        if self.body.len() > MAX_INPUT
            || self.raw_bytes.as_ref().is_some_and(|b| b.len() > MAX_INPUT)
            || self.properties.len() > MAX_PROPERTIES
        {
            return Err(OVER_BUDGET.into());
        }
        let broker_bytes = [
            &self.subject,
            &self.message_id,
            &self.correlation_id,
            &self.content_type,
            &self.session_id,
            &self.to,
            &self.reply_to,
            &self.ttl_seconds,
            &self.scheduled_enqueue_time,
            &self.schedule_in_minutes,
        ]
        .into_iter()
        .chain(self.partition_key.iter())
        .chain(self.reply_to_session_id.iter())
        .map(String::len)
        .sum::<usize>();
        let custom = self
            .properties
            .iter()
            .map(super::PropertyDraft::input_bytes);
        if broker_bytes + custom.sum::<usize>() > MAX_METADATA {
            return Err(OVER_BUDGET.into());
        }
        Ok(())
    }

    fn resolve_route(&self) -> Result<(&Preset, &Profile), String> {
        let profile = self.preset.profile.as_ref().ok_or("Reconnect to review.")?;
        let preset = self.preset.selected().ok_or("Choose a valid preset.")?;
        let target = self.send_target();
        if profile.scope.as_ref().is_some_and(|scope| scope != &target) {
            return Err("Preset destination is outside this connection’s scope.".into());
        }
        preset.check_profile(self.ns, profile.environment)?;
        self.check_saved(preset)?;
        Ok((preset, profile))
    }

    fn resolve_preset(&self) -> Result<Resolution, String> {
        let (preset, profile) = self.resolve_route()?;
        if self.schedule_minutes()?.is_some() || self.repeat != 1 {
            return Err("Use one copy and an absolute enqueue time or no delay.".into());
        }
        self.check_draft_size()?;
        let resolved = preset.resolve(
            self.ns,
            profile.environment,
            self.preset.filename.as_deref(),
            self.compose()?,
        )?;
        sift_backend::validate_publish_message(&resolved.message).map_err(|err| err.message)?;
        Ok(resolved)
    }

    pub(super) fn review_preset(&mut self) {
        self.preset.reset_review();
        match self.resolve_preset() {
            Ok(resolved) => {
                self.preset.review = Some(Box::new(resolved));
                self.error = None;
            }
            Err(error) => self.error = Some(error),
        }
    }

    fn confirmed(&self) -> bool {
        let Some(profile) = &self.preset.profile else {
            return false;
        };
        let target = self.send_target();
        let typed = &self.preset.confirmation;
        let endpoint = WriteEndpoint {
            actual_name: target.name(),
            environment: profile.environment,
            typed_name: Some(typed),
        };
        matches_typed_name(target.name(), typed)
            && authorize_apply(true, None, Some(endpoint)).is_ok()
    }

    pub(super) fn reviewed_message(&mut self) -> Option<Vec<OutboundMessage>> {
        if let Some(review) = &self.preset.review
            && self.confirmed()
            && self.repeat == 1
            && self.schedule_minutes() == Ok(None)
        {
            self.preset.confirmation.clear();
            return Some(vec![review.message.clone()]);
        }
        self.error = Some("Review the resolved values and confirm the destination.".into());
        None
    }

    pub(super) fn show_review(
        &mut self,
        ui: &mut egui::Ui,
        action: &mut Option<SendAction>,
    ) -> bool {
        let (Some(review), Some(profile), Some(preset)) = (
            &self.preset.review,
            &self.preset.profile,
            self.preset.selected(),
        ) else {
            return false;
        };
        let target = self.send_target();
        ui.heading("Review resolved values");
        crate::ui::environment_badge::badge(ui, profile.environment);
        ui.label(format!("Profile: {} ({})", profile.name, self.ns));
        ui.strong(format!("{} → {} {target}", preset.alias(), target.kind()));
        let message = &review.message;
        let size = message
            .raw_bytes
            .as_ref()
            .map_or(message.body.len(), Vec::len);
        ui.label(format!("One message · {size} bytes"));
        if let Some(ttl) = message.time_to_live {
            ui.label(format!("TTL: {} ms (draft)", ttl.as_millis()));
        }
        if let Some(time) = message.scheduled_enqueue_time {
            ui.label(format!("Scheduled: {time} (draft)"));
        }
        let pages = review.review.len().div_ceil(8);
        if pages > 1 {
            let page = &mut self.preset.page;
            ui.horizontal(|ui| {
                if ui.button("Previous fields").clicked() {
                    *page = page.saturating_sub(1);
                }
                ui.label(format!("{} / {pages}", *page + 1));
                if ui.button("Next fields").clicked() {
                    *page = (*page + 1).min(pages - 1);
                }
            });
        }
        egui::ScrollArea::vertical()
            .id_salt(("review", self.preset.page))
            .max_height(ui.ctx().content_rect().height() * 0.4)
            .show(ui, |ui| {
                for row in review.review.iter().skip(self.preset.page * 8).take(8) {
                    ui.separator();
                    ui.label(format!("{} · {}", row.key, row.origin));
                    if let Some(value) = &row.value {
                        ui.monospace(format!("{}: {:?}", value.kind().label(), value.text()));
                    } else {
                        ui.weak("Omitted");
                    }
                }
            });
        if let Some(error) = &self.error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
        ui.label(format!("Type {target} to confirm the destination"));
        let input = egui::TextEdit::singleline(&mut self.preset.confirmation);
        ui.add(input.hint_text(target.name()));
        ui.horizontal(|ui| {
            if ui
                .add_enabled(self.confirmed(), egui::Button::new("Send reviewed message"))
                .clicked()
            {
                *action = Some(SendAction::Send);
            }
            if ui.button("Back to draft").clicked() {
                self.preset.reset_review();
                self.error = None;
            }
        });
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sift_backend::NamespaceId;
    use sift_core::message::PropertyValue;

    pub(super) fn preset_dialog() -> SendDialog {
        let mut dialog = SendDialog::new(NamespaceId::nil(), EntityPath::Queue("first".into()));
        let json = r#"{
            "version":1,"alias":"sample","environment":"prod",
            "profile_id":"00000000-0000-0000-0000-000000000000",
            "destination":{"topic":"second"},"fields":[
                {"key":"correlation_id","source":"uuid"},
                {"key":"app.request","source":"uuid"}
            ]
        }"#;
        dialog.preset.selected = Some(Preset::read(json.as_bytes()));
        dialog.preset.profile = Some(Profile {
            generation: RequestId(5),
            name: "Sample".into(),
            environment: Some(ProfileEnvironment::Prod),
            scope: None,
        });
        dialog
    }

    #[test]
    fn review_is_inert_and_confirmation_consumes_the_frozen_message() {
        let mut dialog = preset_dialog();
        let original = vec![0, 0xff, 1];
        assert!(dialog.build().is_none());
        dialog.open_payload_file(Some("sample.bin"), original.clone());
        let review = dialog.preset.review.as_ref().expect("resolved");
        let expected = review.message.correlation_id.clone().expect("generated");
        let ctx = egui::Context::default();
        crate::icons::install(&ctx);
        for _ in 0..3 {
            let _ = ctx.run_ui(egui::RawInput::default(), |ui| {
                let action =
                    super::super::show(ui.ctx(), &mut dialog, Some(ProfileEnvironment::Prod));
                assert_eq!(action, None);
            });
        }
        dialog.preset.confirmation = "first".into();
        assert!(dialog.build().is_none());
        dialog.preset.confirmation = "second".into();
        assert_eq!(dialog.send_target(), EntityPath::Topic("second".into()));
        let messages = dialog.build().expect("confirmed");
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].payload(), original);
        assert_eq!(messages[0].correlation_id.as_ref(), Some(&expected));
        let request = PropertyValue::String(expected);
        assert_eq!(messages[0].application_properties[0].1, request);
        assert!(dialog.build().is_none());
    }

    #[test]
    fn successive_payload_reviews_refresh_inference_but_keep_explicit_types() {
        let mut dialog = preset_dialog();
        for (bytes, expected) in [
            (b"{}".to_vec(), Some("application/json")),
            (b"<event/>".to_vec(), Some("application/xml")),
            (vec![0xff], None),
        ] {
            dialog.open_payload_file(None, bytes.clone());
            let review = dialog.preset.review.as_ref().expect("resolved");
            assert_eq!(review.message.content_type.as_deref(), expected);
            assert_eq!(review.message.payload(), bytes);
        }
        dialog.content_type = "application/example".into();
        dialog.open_payload_file(None, b"{}".to_vec());
        dialog.review_preset();
        let review = dialog.preset.review.as_ref().expect("resolved");
        let actual = review.message.content_type.as_deref();
        assert_eq!(actual, Some("application/example"));
    }

    #[test]
    fn existing_drafts_cannot_bypass_limits_or_trim_protected_text() {
        use sift_core::send_preset::{MAX_INPUT, OVER_BUDGET};

        let mut dialog = preset_dialog();
        let json = r#"{
            "version":1,"alias":"label","environment":"prod",
            "profile_id":"00000000-0000-0000-0000-000000000000",
            "destination":{"queue":"sample"},"fields":[
                {"key":"subject","source":{"literal":"rush"}}
            ]
        }"#;
        dialog.select_preset(Preset::read(json.as_bytes()));
        for subject in [" rush ", " "] {
            dialog.subject = subject.into();
            assert!(dialog.resolve_preset().is_err());
        }
        dialog.subject.clear();
        let resolved = dialog.resolve_preset().expect("missing uses default");
        assert_eq!(resolved.message.subject.as_deref(), Some("rush"));
        dialog.raw_bytes = Some(vec![0; MAX_INPUT + 1]);
        assert_eq!(dialog.resolve_preset().expect_err("oversized"), OVER_BUDGET);
    }

    #[test]
    fn legacy_template_survives_and_scope_or_reconnect_blocks_submit() {
        let mut dialog = preset_dialog();
        let template = r#"{
            "format":"sift-message","version":1,"body":{"encoding":"utf8","data":"legacy"},
            "application_properties":[{"name":"flag","value":"true"}]
        }"#;
        let message = crate::message_files::parse_template_json(template).expect("legacy");
        dialog.load_message(message);
        dialog.review_preset();
        let review = dialog.preset.review.as_ref().expect("resolved");
        assert_eq!(review.message.payload(), b"legacy");
        let flag = PropertyValue::from("true");
        assert_eq!(review.message.application_properties[0].1, flag);
        dialog.preset.confirmation = "second".into();
        dialog.sync_profile(None);
        assert!(dialog.build().is_none());
        let mut scoped = preset_dialog();
        scoped.preset.profile.as_mut().expect("profile").scope = Some(scoped.target.clone());
        scoped.review_preset();
        assert!(scoped.preset.review.is_none());
        assert!(scoped.build().is_none());
    }
}
