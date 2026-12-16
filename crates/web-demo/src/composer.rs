//! Shared composer controller and message template bridge for the browser demo.
//!
//! Routes Send, Resend, park/reopen draft, and `.sift-message.json` template
//! upload/download through `sift_ui::ui::send_dialog` and `sift_ui::message_files`
//! while keeping `app.rs` focused on the in-memory Service Bus simulation.

use std::time::Duration;

use sift_backend::{EntityPath, NamespaceId};
use sift_core::body::{DecodedBody, decode};
use sift_core::config::ProfileEnvironment;
use sift_core::message::{MessageState, OutboundMessage, SiftMessage};
use sift_core::message_batch::{BatchPreflight, ExportFormat, ExportRows};
use sift_ui::message_files::{
    COMPOSED_TEMPLATE_FILE_NAME, TEMPLATE_MIME_TYPE, body_bytes, body_file_name, body_mime_type,
    parse_template_bytes, serialize_message_template, serialize_outbound_template,
    template_file_name,
};
use sift_ui::state::{Connection, Loadable};
use sift_ui::ui::dialogs::{self, ConfirmAction, ConfirmDialog, PendingConfirm};
use sift_ui::ui::send_dialog::{self, SendAction, SendDialog};
use time::OffsetDateTime;

use crate::browser_files::{BrowserFileBridge, CompletedUpload, UploadKind};

const DEFAULT_DEMO_TTL: Duration = Duration::from_hours(336);
/// Upper bound on relative schedule delay in minutes (~10 years) so arithmetic
/// on `OffsetDateTime` cannot overflow on extreme user input.
const MAX_SCHEDULE_MINUTES: i64 = 5_256_000;

/// Validated messages ready to insert into the simulated namespace.
#[derive(Debug, Clone)]
pub struct SubmittedBatch {
    pub target: EntityPath,
    pub messages: Vec<OutboundMessage>,
    pub schedule_minutes: Option<i64>,
    pub imported: bool,
}

/// Side effect returned by `DemoComposer::show` for `DemoApp` to apply.
#[derive(Debug)]
pub enum ComposerOutcome {
    None,
    Notice(String),
    Submitted(SubmittedBatch),
}

/// Manages the active/parked `SendDialog` and its browser file bridge.
#[derive(Debug, Default)]
pub struct DemoComposer {
    dialog: Option<SendDialog>,
    confirm: Option<ConfirmDialog>,
    parked_draft: Option<SendDialog>,
    generation: u64,
    files: BrowserFileBridge,
}

impl DemoComposer {
    /// Whether a composed draft is currently parked in the top bar.
    pub fn is_parked(&self) -> bool {
        self.parked_draft.is_some()
    }

    /// Namespace of the active dialog, excluding any separately parked draft.
    pub fn dialog_namespace(&self) -> Option<NamespaceId> {
        self.dialog.as_ref().map(|dialog| dialog.ns)
    }

    /// Open a fresh composer or batch preflight while a single-message draft is parked.
    pub fn open(
        &mut self,
        ns: NamespaceId,
        target: EntityPath,
        prefill: Option<OutboundMessage>,
    ) -> Result<(), &'static str> {
        if self.is_parked() && prefill.is_some() {
            return Err("Reopen the existing send draft first.");
        }
        self.files.cancel_picker();
        self.generation = self.generation.wrapping_add(1);
        self.confirm = None;
        self.dialog = Some(match prefill {
            Some(outbound) => SendDialog::prefilled(ns, target, outbound),
            None if self.is_parked() => SendDialog::batch_only(ns, target),
            None => SendDialog::new(ns, target),
        });
        Ok(())
    }

    /// Reopen a previously parked send draft.
    pub fn reopen(&mut self) {
        if let Some(draft) = self.parked_draft.take() {
            self.files.cancel_picker();
            self.generation = self.generation.wrapping_add(1);
            self.confirm = None;
            self.dialog = Some(draft);
        }
    }

    /// Download the raw or decoded body of an inspected message.
    pub fn save_message_body(&self, message: &SiftMessage) -> Result<String, String> {
        let file_name = body_file_name(message);
        let mime = body_mime_type(message);
        self.files
            .download_bytes(&file_name, mime, body_bytes(message))?;
        Ok(format!("Downloaded {file_name}"))
    }

    /// Download a reusable `.sift-message.json` template from an inspected message.
    pub fn save_message_template(&self, message: &SiftMessage) -> Result<String, String> {
        let json = serialize_message_template(message)?;
        let file_name = template_file_name(message);
        self.files
            .download_bytes(&file_name, TEMPLATE_MIME_TYPE, json.as_bytes())?;
        Ok(format!("Downloaded {file_name}"))
    }

    pub fn export_rows(
        &self,
        format: ExportFormat,
        rows: Result<ExportRows, String>,
    ) -> Result<String, String> {
        let bytes = rows?.encode(format)?;
        let file_name = format!("messages.{}", format.extension());
        self.files
            .download_bytes(&file_name, format.mime_type(), &bytes)?;
        Ok(format!("Downloaded {file_name}"))
    }

    /// Apply any completed asynchronous browser file uploads to the current draft.
    pub fn poll_uploads(&mut self) -> Option<String> {
        let uploads = self.files.drain_uploads();
        let mut notice = None;
        for upload in uploads {
            if let Some(message) = self.apply_upload(upload) {
                notice = Some(message);
            }
        }
        notice
    }

    fn apply_upload(&mut self, upload: CompletedUpload) -> Option<String> {
        if upload.generation != self.generation {
            return None;
        }
        let dialog = self.dialog.as_mut()?;
        if upload.kind == UploadKind::Batch {
            dialog.batch_loading = false;
            if let Some(result) = upload.result {
                let preflight = match result {
                    Ok(bytes) => BatchPreflight::inspect(&upload.file_name, &bytes),
                    Err(error) => BatchPreflight::unreadable(error),
                };
                dialog.load_batch(upload.file_name, preflight);
            }
            return None;
        }
        match upload.result? {
            Err(error) => {
                dialog.error = Some(error);
                None
            }
            Ok(bytes) => match upload.kind {
                UploadKind::Payload => {
                    dialog.load_payload(bytes);
                    Some(format!("Loaded payload '{}'", upload.file_name))
                }
                UploadKind::Template => match parse_template_bytes(&bytes) {
                    Ok(outbound) => {
                        dialog.load_message(outbound);
                        Some(format!("Loaded template '{}'", upload.file_name))
                    }
                    Err(error) => {
                        dialog.error = Some(error);
                        None
                    }
                },
                UploadKind::Batch => None, // consumed above
            },
        }
    }

    /// Render the shared `SendDialog` modal when open and handle its actions.
    #[allow(clippy::too_many_lines)] // one dispatch arm per composer action and modal outcome
    pub fn show<F>(
        &mut self,
        ctx: &egui::Context,
        environment: Option<ProfileEnvironment>,
        requires_session: F,
    ) -> ComposerOutcome
    where
        F: FnOnce(&EntityPath) -> bool,
    {
        let upload_notice = self.poll_uploads();
        let Some(mut dialog) = self.dialog.take() else {
            return upload_notice.map_or(ComposerOutcome::None, ComposerOutcome::Notice);
        };
        if let Some(mut confirm) = self.confirm.take() {
            match dialogs::show_confirm(ctx, &mut confirm) {
                Some(ConfirmAction::Confirm) => {
                    if let Some(imported) = dialog.reviewable_batch() {
                        let batch = SubmittedBatch {
                            target: dialog.target.clone(),
                            messages: imported
                                .items()
                                .iter()
                                .map(|item| item.message.clone())
                                .collect(),
                            schedule_minutes: None,
                            imported: true,
                        };
                        self.files.cancel_picker();
                        self.generation = self.generation.wrapping_add(1);
                        self.dialog = Some(dialog);
                        return ComposerOutcome::Submitted(batch);
                    }
                }
                Some(ConfirmAction::Close) => {}
                None => self.confirm = Some(confirm),
            }
            self.dialog = Some(dialog);
            return ComposerOutcome::None;
        }

        let outcome = match send_dialog::show(ctx, &mut dialog, environment) {
            Some(SendAction::Send) => {
                let needs_session = requires_session(&dialog.target);
                match validate_submission(&mut dialog, needs_session) {
                    Ok(batch) => {
                        self.files.cancel_picker();
                        self.generation = self.generation.wrapping_add(1);
                        self.dialog = Some(dialog);
                        return ComposerOutcome::Submitted(batch);
                    }
                    Err(error) => {
                        if let Some(error) = error {
                            dialog.error = Some(error);
                        }
                        self.dialog = Some(dialog);
                        ComposerOutcome::None
                    }
                }
            }
            Some(SendAction::LoadBatch) => {
                self.generation = self.generation.wrapping_add(1);
                match self
                    .files
                    .pick_file(ctx, self.generation, UploadKind::Batch)
                {
                    Ok(()) => dialog.batch_loading = true,
                    Err(error) => {
                        dialog.load_batch(String::new(), BatchPreflight::unreadable(error));
                    }
                }
                self.dialog = Some(dialog);
                ComposerOutcome::None
            }
            Some(SendAction::ReviewBatch) => {
                if let Some(batch) = dialog.reviewable_batch() {
                    let items = batch.items();
                    let missing_session = requires_session(&dialog.target)
                        .then(|| {
                            items.iter().find(|item| {
                                item.message
                                    .session_id
                                    .as_ref()
                                    .is_none_or(String::is_empty)
                            })
                        })
                        .flatten();
                    if let Some(item) = missing_session {
                        dialog.error = Some(format!(
                            "{}: the destination requires a session ID.",
                            item.location
                        ));
                    } else {
                        self.confirm = Some(ConfirmDialog::new(
                            PendingConfirm::SendImportedBatch {
                                ns: dialog.ns,
                                target: dialog.target.clone(),
                                count: items.len(),
                            },
                            environment,
                            "Web demo",
                            "Web demo (simulation)".into(),
                            environment == Some(ProfileEnvironment::Prod),
                        ));
                    }
                }
                self.dialog = Some(dialog);
                ComposerOutcome::None
            }
            Some(SendAction::LoadPayload) => {
                self.generation = self.generation.wrapping_add(1);
                if let Err(error) = self
                    .files
                    .pick_file(ctx, self.generation, UploadKind::Payload)
                {
                    dialog.error = Some(error);
                }
                self.dialog = Some(dialog);
                ComposerOutcome::None
            }
            Some(SendAction::LoadTemplate) => {
                self.generation = self.generation.wrapping_add(1);
                if let Err(error) = self
                    .files
                    .pick_file(ctx, self.generation, UploadKind::Template)
                {
                    dialog.error = Some(error);
                }
                self.dialog = Some(dialog);
                ComposerOutcome::None
            }
            Some(SendAction::SaveTemplate) => {
                if let Some(outbound) = dialog.build_message() {
                    let result = serialize_outbound_template(&outbound).and_then(|json| {
                        self.files.download_bytes(
                            COMPOSED_TEMPLATE_FILE_NAME,
                            TEMPLATE_MIME_TYPE,
                            json.as_bytes(),
                        )
                    });
                    match result {
                        Ok(()) => {
                            dialog.error = None;
                            self.dialog = Some(dialog);
                            ComposerOutcome::Notice(format!(
                                "Downloaded {COMPOSED_TEMPLATE_FILE_NAME}"
                            ))
                        }
                        Err(error) => {
                            dialog.error = Some(error);
                            self.dialog = Some(dialog);
                            ComposerOutcome::None
                        }
                    }
                } else {
                    // Validation error already populated on `dialog.error`.
                    self.dialog = Some(dialog);
                    ComposerOutcome::None
                }
            }
            Some(SendAction::SetAside) => {
                self.files.cancel_picker();
                self.generation = self.generation.wrapping_add(1);
                self.parked_draft = Some(dialog);
                ComposerOutcome::Notice("Send draft set aside".to_owned())
            }
            Some(SendAction::ReopenDraft) => {
                self.reopen();
                ComposerOutcome::None
            }
            Some(SendAction::Close) => {
                self.files.cancel_picker();
                self.generation = self.generation.wrapping_add(1);
                ComposerOutcome::None
            }
            None => {
                self.dialog = Some(dialog);
                ComposerOutcome::None
            }
        };

        match outcome {
            ComposerOutcome::None => {
                upload_notice.map_or(ComposerOutcome::None, ComposerOutcome::Notice)
            }
            other => other,
        }
    }

    pub fn finish_submission(&mut self, result: Result<(), String>) {
        match result {
            Ok(()) => self.dialog = None,
            Err(error) => {
                if let Some(dialog) = &mut self.dialog {
                    dialog.error = Some(error);
                }
            }
        }
    }

    #[cfg(test)]
    pub fn dialog(&self) -> Option<&SendDialog> {
        self.dialog.as_ref()
    }

    #[cfg(test)]
    pub fn dialog_mut(&mut self) -> Option<&mut SendDialog> {
        self.dialog.as_mut()
    }

    #[cfg(test)]
    pub fn park_for_test(&mut self) {
        self.files.cancel_picker();
        self.generation = self.generation.wrapping_add(1);
        self.parked_draft = self.dialog.take();
    }

    #[cfg(test)]
    pub fn submit_for_test(&mut self, requires_session: bool) -> Result<SubmittedBatch, String> {
        let Some(dialog) = self.dialog.as_mut() else {
            return Err("No send dialog is open.".to_owned());
        };
        match validate_submission(dialog, requires_session) {
            Ok(batch) => {
                self.files.cancel_picker();
                self.generation = self.generation.wrapping_add(1);
                self.dialog = None;
                Ok(batch)
            }
            Err(error) => {
                if let Some(error) = error {
                    dialog.error = Some(error);
                }
                Err(dialog
                    .error
                    .clone()
                    .unwrap_or_else(|| "Validation failed.".to_owned()))
            }
        }
    }

    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub fn save_composed_template_for_test(&mut self) -> Result<String, String> {
        let Some(dialog) = self.dialog.as_mut() else {
            return Err("No send dialog is open.".to_owned());
        };
        let Some(outbound) = dialog.build_message() else {
            return Err(dialog
                .error
                .clone()
                .unwrap_or_else(|| "Validation failed.".to_owned()));
        };
        let json = serialize_outbound_template(&outbound)?;
        self.files.download_bytes(
            COMPOSED_TEMPLATE_FILE_NAME,
            TEMPLATE_MIME_TYPE,
            json.as_bytes(),
        )?;
        dialog.error = None;
        Ok(format!("Downloaded {COMPOSED_TEMPLATE_FILE_NAME}"))
    }

    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub fn enqueue_test_upload(
        &self,
        generation: u64,
        kind: UploadKind,
        file_name: impl Into<String>,
        result: Result<Vec<u8>, String>,
    ) {
        self.files.enqueue_test_upload(CompletedUpload {
            generation,
            kind,
            file_name: file_name.into(),
            result: Some(result),
        });
    }

    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub fn take_test_downloads(&self) -> Vec<crate::browser_files::RecordedDownload> {
        self.files.take_test_downloads()
    }
}

/// Validate a composer dialog and build the outbound message batch.
///
/// `Err(Some(msg))` supplies a new error to display; `Err(None)` indicates
/// `dialog.build()` already wrote the validation error into `dialog.error`.
fn validate_submission(
    dialog: &mut SendDialog,
    requires_session: bool,
) -> Result<SubmittedBatch, Option<String>> {
    let schedule_minutes = dialog.schedule_minutes().map_err(Some)?;
    if let Some(minutes) = schedule_minutes
        && minutes > MAX_SCHEDULE_MINUTES
    {
        return Err(Some(
            "Schedule delay must be within 10 years (5,256,000 minutes).".to_owned(),
        ));
    }
    let Some(messages) = dialog.build() else {
        return Err(None);
    };
    if requires_session && messages.first().is_some_and(|m| m.session_id.is_none()) {
        return Err(Some(
            "Session id is required for session-enabled entities.".to_owned(),
        ));
    }
    Ok(SubmittedBatch {
        target: dialog.target.clone(),
        messages,
        schedule_minutes,
        imported: false,
    })
}

/// Convert a validated outbound batch into simulated `SiftMessage` deliveries.
pub fn build_simulated_messages(
    batch: &SubmittedBatch,
    next_sequence: &mut i64,
    now: OffsetDateTime,
) -> Vec<SiftMessage> {
    batch
        .messages
        .iter()
        .map(|outbound| {
            let scheduled_enqueue_time = batch
                .schedule_minutes
                .and_then(|minutes| now.checked_add(time::Duration::minutes(minutes)))
                .or(outbound.scheduled_enqueue_time);
            let enqueued = scheduled_enqueue_time
                .filter(|time| *time > now)
                .unwrap_or(now);
            let state = if enqueued > now {
                MessageState::Scheduled
            } else {
                MessageState::Active
            };
            let sequence = *next_sequence;
            *next_sequence += 1;
            let effective_ttl = outbound.time_to_live.unwrap_or(DEFAULT_DEMO_TTL);
            let expires_at = time::Duration::try_from(effective_ttl)
                .ok()
                .and_then(|ttl| enqueued.checked_add(ttl));
            SiftMessage {
                sequence_number: sequence,
                message_id: outbound
                    .message_id
                    .clone()
                    .or_else(|| Some(format!("msg-{sequence:06}"))),
                subject: outbound.subject.clone(),
                content_type: outbound.content_type.clone(),
                correlation_id: outbound.correlation_id.clone(),
                session_id: outbound.session_id.clone(),
                partition_key: outbound.partition_key.clone(),
                reply_to_session_id: outbound.reply_to_session_id.clone(),
                reply_to: outbound.reply_to.clone(),
                to: outbound.to.clone(),
                enqueued_time: Some(enqueued),
                expires_at,
                scheduled_enqueue_time,
                enqueued_sequence_number: None,
                time_to_live: outbound.time_to_live,
                delivery_count: Some(0),
                state,
                lock_token: None,
                locked_until: None,
                dead_letter_reason: None,
                dead_letter_error_description: None,
                dead_letter_source: None,
                broker_ids: None,
                application_properties: outbound.application_properties.clone(),
                body: simulated_body(outbound.payload(), batch.imported),
            }
        })
        .collect()
}

fn simulated_body(bytes: Vec<u8>, imported: bool) -> DecodedBody {
    if imported && bytes.starts_with(&[0x1f, 0x8b]) {
        // The demo runs on the browser thread; preserve imported compression
        // without potentially inflating every body in the same frame.
        DecodedBody::opaque_gzip(bytes)
    } else {
        decode(bytes)
    }
}

/// Whether sending to `target` requires a non-empty `session_id`.
pub fn target_requires_session(connections: &[Connection], target: &EntityPath) -> bool {
    let Some(tree) = connections.first().map(|connection| &connection.tree) else {
        return false;
    };
    match target {
        EntityPath::Queue(name) => match &tree.queues {
            Loadable::Loaded(queues) => queues
                .iter()
                .find(|queue| queue.properties.name == *name)
                .is_some_and(|queue| queue.properties.requires_session),
            _ => false,
        },
        EntityPath::Topic(topic) => match tree.subscriptions.get(topic) {
            Some(Loadable::Loaded(subscriptions)) => subscriptions
                .iter()
                .any(|subscription| subscription.properties.requires_session),
            _ => false,
        },
        EntityPath::Subscription { topic, name } => match tree.subscriptions.get(topic) {
            Some(Loadable::Loaded(subscriptions)) => subscriptions
                .iter()
                .find(|subscription| subscription.properties.name == *name)
                .is_some_and(|subscription| subscription.properties.requires_session),
            _ => false,
        },
        EntityPath::Rule { .. } => false,
    }
}

/// Human-readable status notice summarizing a submitted batch.
pub fn submission_notice(batch: &SubmittedBatch) -> String {
    let count = batch.messages.len();
    let noun = if count == 1 { "message" } else { "messages" };
    if batch.imported {
        format!(
            "Sent {count} imported {noun} to '{}' in the simulation",
            batch.target
        )
    } else if let Some(minutes) = batch.schedule_minutes {
        format!(
            "Scheduled {count} {noun} to '{}' in {minutes} min",
            batch.target
        )
    } else if let Some(at) = batch
        .messages
        .first()
        .and_then(|message| message.scheduled_enqueue_time)
        && at > OffsetDateTime::now_utc()
    {
        format!("Scheduled {count} {noun} to '{}' at {at}", batch.target)
    } else {
        format!("Sent {count} {noun} to '{}'", batch.target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;
    use uuid::Uuid;

    const NS: NamespaceId = Uuid::from_u128(0x1111_2222_3333_4444_5555_6666_7777_8888);

    #[test]
    fn composer_submission_maps_all_fields_copies_and_relative_schedule() {
        let mut composer = DemoComposer::default();
        composer
            .open(NS, EntityPath::Queue("orders".to_owned()), None)
            .expect("open composer");

        let dialog = composer.dialog_mut().expect("dialog open");
        dialog.body = r#"{"orderId":"ORD-9001"}"#.to_owned();
        dialog.message_id = "custom-9001".to_owned();
        dialog.subject = "order.dispatched".to_owned();
        dialog.content_type = "application/json".to_owned();
        dialog.correlation_id = "corr-9001".to_owned();
        dialog.session_id = "sess-9001".to_owned();
        dialog.to = "orders".to_owned();
        dialog.reply_to = "order-acks".to_owned();
        dialog.ttl_seconds = "45.5".to_owned();
        dialog.schedule_in_minutes = "15".to_owned();
        dialog.repeat = 3;
        dialog.properties = vec![
            ("tenant".to_owned(), "northstar".into()).into(),
            send_dialog::PropertyDraft::default(),
            ("priority".to_owned(), "high".into()).into(),
        ];

        let batch = composer.submit_for_test(true).expect("valid submission");
        assert!(composer.dialog().is_none());
        assert_eq!(batch.messages.len(), 3);
        assert_eq!(batch.schedule_minutes, Some(15));
        assert_eq!(
            submission_notice(&batch),
            "Scheduled 3 messages to 'orders' in 15 min"
        );

        let now = datetime!(2026-12-09 18:00 UTC);
        let mut next_seq = 500;
        let built = build_simulated_messages(&batch, &mut next_seq, now);
        assert_eq!(next_seq, 503);
        assert_eq!(built.len(), 3);
        for (idx, msg) in built.iter().enumerate() {
            assert_eq!(msg.sequence_number, 500 + i64::try_from(idx).unwrap());
            assert_eq!(msg.message_id.as_deref(), Some("custom-9001"));
            assert_eq!(msg.subject.as_deref(), Some("order.dispatched"));
            assert_eq!(msg.content_type.as_deref(), Some("application/json"));
            assert_eq!(msg.correlation_id.as_deref(), Some("corr-9001"));
            assert_eq!(msg.session_id.as_deref(), Some("sess-9001"));
            assert_eq!(msg.to.as_deref(), Some("orders"));
            assert_eq!(msg.reply_to.as_deref(), Some("order-acks"));
            assert_eq!(msg.time_to_live, Some(Duration::from_millis(45_500)));
            assert_eq!(msg.state, MessageState::Scheduled);
            assert_eq!(msg.enqueued_time, Some(now + time::Duration::minutes(15)));
            assert_eq!(
                msg.expires_at,
                Some(now + time::Duration::minutes(15) + time::Duration::milliseconds(45_500))
            );
            assert_eq!(
                msg.application_properties,
                vec![
                    ("tenant".to_owned(), "northstar".into()),
                    ("priority".to_owned(), "high".into()),
                ]
            );
            assert_eq!(msg.body.bytes, br#"{"orderId":"ORD-9001"}"#);
        }
    }

    #[test]
    fn composer_validates_ttl_schedule_and_required_session_id() {
        let mut composer = DemoComposer::default();
        composer
            .open(NS, EntityPath::Queue("session-work".to_owned()), None)
            .expect("open composer");

        composer.dialog_mut().expect("dialog").schedule_in_minutes = "-5".to_owned();
        assert!(composer.submit_for_test(false).is_err());
        assert!(composer.dialog().is_some());

        composer.dialog_mut().expect("dialog").schedule_in_minutes = "999999999999".to_owned();
        assert!(composer.submit_for_test(false).is_err());

        composer
            .dialog_mut()
            .expect("dialog")
            .schedule_in_minutes
            .clear();
        composer.dialog_mut().expect("dialog").ttl_seconds = "1.2345".to_owned();
        assert!(composer.submit_for_test(false).is_err());

        composer.dialog_mut().expect("dialog").ttl_seconds.clear();
        let err = composer
            .submit_for_test(true)
            .expect_err("session id required");
        assert!(err.contains("Session id"));
        assert!(composer.dialog().is_some());

        composer.dialog_mut().expect("dialog").session_id = "order-1042".to_owned();
        assert!(composer.submit_for_test(true).is_ok());
    }

    #[test]
    fn park_preflight_at_another_destination_and_reopen_preserves_draft() {
        let mut composer = DemoComposer::default();
        composer
            .open(NS, EntityPath::Queue("orders".to_owned()), None)
            .expect("open composer");
        composer.dialog_mut().expect("dialog").body = "draft body".to_owned();
        composer.dialog_mut().expect("dialog").subject = "draft.subject".to_owned();

        composer.park_for_test();
        assert!(composer.is_parked());
        composer
            .open(NS, EntityPath::Queue("payment-capture".to_owned()), None)
            .expect("open a separate batch preflight");
        assert_eq!(
            composer.dialog().unwrap().target,
            EntityPath::Queue("payment-capture".into())
        );
        let err = composer
            .open(
                NS,
                EntityPath::Queue("payment-capture".to_owned()),
                Some(OutboundMessage::default()),
            )
            .expect_err("parked draft blocks a resend replacing it");
        assert!(err.contains("Reopen"));

        composer.reopen();
        assert!(!composer.is_parked());
        let dialog = composer.dialog().expect("reopened draft");
        assert_eq!(dialog.target, EntityPath::Queue("orders".to_owned()));
        assert_eq!(dialog.body, "draft body");
        assert_eq!(dialog.subject, "draft.subject");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn template_upload_download_round_trip_and_malformed_rejection() {
        let mut composer = DemoComposer::default();
        composer
            .open(NS, EntityPath::Queue("orders".to_owned()), None)
            .expect("open composer");
        let dialog = composer.dialog_mut().expect("dialog");
        dialog.body = r#"{"event":"template.test"}"#.to_owned();
        dialog.message_id = "tpl-001".to_owned();
        dialog.subject = "template.subject".to_owned();
        dialog.content_type = "application/json".to_owned();
        dialog.correlation_id = "corr-tpl".to_owned();
        dialog.to = "orders".to_owned();
        dialog.reply_to = "order-replies".to_owned();
        dialog.ttl_seconds = "12.5".to_owned();
        dialog.properties = vec![("env".to_owned(), "demo".into()).into()];

        let notice = composer
            .save_composed_template_for_test()
            .expect("download template");
        assert_eq!(notice, "Downloaded message.sift-message.json");
        let downloads = composer.take_test_downloads();
        assert_eq!(downloads.len(), 1);
        assert_eq!(downloads[0].file_name, "message.sift-message.json");
        assert_eq!(downloads[0].mime_type, TEMPLATE_MIME_TYPE);
        let exported_bytes = downloads[0].bytes.clone();

        // Open a fresh composer and reject malformed JSON without panicking or losing fields.
        composer
            .open(NS, EntityPath::Queue("payment-capture".to_owned()), None)
            .expect("open fresh composer");
        composer.dialog_mut().expect("dialog").body = "keep me".to_owned();
        let generation = composer.generation();

        composer.enqueue_test_upload(
            generation,
            UploadKind::Template,
            "broken.sift-message.json",
            Ok(b"{not valid json".to_vec()),
        );
        assert!(composer.poll_uploads().is_none());
        let dialog = composer.dialog().expect("dialog stays open");
        assert_eq!(dialog.body, "keep me");
        assert!(
            dialog
                .error
                .as_deref()
                .is_some_and(|e| e.contains("invalid message template JSON"))
        );

        // Reject non-UTF-8 bytes cleanly.
        composer.enqueue_test_upload(
            generation,
            UploadKind::Template,
            "binary.bin",
            Ok(vec![0xff, 0xfe, 0x00]),
        );
        assert!(composer.poll_uploads().is_none());
        assert!(
            composer
                .dialog()
                .expect("dialog")
                .error
                .as_deref()
                .is_some_and(|e| e.contains("UTF-8"))
        );

        // Stale upload from an older generation is ignored.
        composer.enqueue_test_upload(
            generation.wrapping_sub(1),
            UploadKind::Template,
            "stale.sift-message.json",
            Ok(exported_bytes.clone()),
        );
        assert!(composer.poll_uploads().is_none());
        assert_eq!(composer.dialog().expect("dialog").body, "keep me");

        // Valid template upload populates every field and clears the prior error.
        composer.enqueue_test_upload(
            generation,
            UploadKind::Template,
            "message.sift-message.json",
            Ok(exported_bytes),
        );
        let loaded_notice = composer.poll_uploads().expect("loaded notice");
        assert_eq!(loaded_notice, "Loaded template 'message.sift-message.json'");
        let dialog = composer.dialog_mut().expect("dialog");
        assert!(dialog.error.is_none());
        assert_eq!(dialog.body, r#"{"event":"template.test"}"#);
        assert_eq!(dialog.message_id, "tpl-001");
        assert_eq!(dialog.subject, "template.subject");
        assert_eq!(dialog.content_type, "application/json");
        assert_eq!(dialog.correlation_id, "corr-tpl");
        assert_eq!(dialog.to, "orders");
        assert_eq!(dialog.reply_to, "order-replies");
        assert_eq!(dialog.ttl_seconds, "12.5");
        assert_eq!(
            dialog.build_message().unwrap().application_properties,
            vec![("env".to_owned(), "demo".into())]
        );

        // Payload upload replaces only the body and preserves properties.
        composer.enqueue_test_upload(
            generation,
            UploadKind::Payload,
            "raw.json",
            Ok(br#"{"replaced":true}"#.to_vec()),
        );
        let payload_notice = composer.poll_uploads().expect("payload notice");
        assert_eq!(payload_notice, "Loaded payload 'raw.json'");
        let dialog = composer.dialog().expect("dialog");
        assert_eq!(dialog.body, r#"{"replaced":true}"#);
        assert_eq!(dialog.subject, "template.subject");
    }

    #[test]
    fn parse_template_bytes_rejects_unsupported_format_and_version() {
        let bad_format =
            br#"{"format":"not-sift","version":1,"body":{"encoding":"utf8","data":""}}"#;
        assert!(parse_template_bytes(bad_format).is_err());

        let bad_version =
            br#"{"format":"sift-message","version":99,"body":{"encoding":"utf8","data":""}}"#;
        assert!(parse_template_bytes(bad_version).is_err());
    }

    #[test]
    fn demo_app_send_opens_composer_and_submits_to_queue_and_topic() {
        use sift_backend::MessageSource;
        use sift_core::message::PropertyValue;
        use sift_ui::state::{AppAction, ScopedEntity};

        use crate::app::{DEMO_NAMESPACE, DemoApp};

        let mut app = DemoApp::seeded();
        let orders_source = MessageSource::main(EntityPath::Queue("orders".to_owned()));
        let before = app.messages[&orders_source].len();

        // Clicking Send opens the real composer without sending immediately.
        app.run_action(AppAction::OpenSendDialog {
            ns: DEMO_NAMESPACE,
            target: EntityPath::Queue("orders".to_owned()),
            prefill: None,
        });
        assert_eq!(app.messages[&orders_source].len(), before);
        let dialog = app.composer.dialog_mut().expect("composer must be open");
        dialog.body = r#"{"eventType":"order.manual","orderId":"ORD-7777"}"#.to_owned();
        dialog.subject = "order.manual".to_owned();
        dialog.content_type = "application/json".to_owned();
        dialog.repeat = 2;

        let needs_session = target_requires_session(&app.connections, &dialog.target);
        assert!(!needs_session);
        let batch = app
            .composer
            .submit_for_test(needs_session)
            .expect("submit queue batch");
        app.apply_submitted_messages(&batch).expect("publish batch");

        assert_eq!(app.messages[&orders_source].len(), before + 2);
        let orders_scoped =
            ScopedEntity::new(DEMO_NAMESPACE, EntityPath::Queue("orders".to_owned()));
        let visible = &app.entities[&orders_scoped].main.rows;
        assert_eq!(visible.len(), before + 2);
        assert_eq!(
            visible.last().and_then(|msg| msg.subject.as_deref()),
            Some("order.manual")
        );

        // A broadcast rule and a SQL match receive one copy each. The
        // Correlation rule requires Int 3, so a string "3" does not route.
        let sub_names = ["fulfillment", "analytics", "notifications"];
        let before_subs: Vec<usize> = sub_names
            .iter()
            .map(|name| {
                let src = MessageSource::main(EntityPath::Subscription {
                    topic: "order-events".to_owned(),
                    name: (*name).to_owned(),
                });
                app.messages[&src].len()
            })
            .collect();
        app.run_action(AppAction::OpenSendDialog {
            ns: DEMO_NAMESPACE,
            target: EntityPath::Topic("order-events".to_owned()),
            prefill: None,
        });
        let dialog = app.composer.dialog_mut().expect("topic composer open");
        dialog.body = r#"{"topicEvent":true}"#.to_owned();
        dialog.subject = "order.broadcast".to_owned();
        dialog.properties = vec![
            ("eventType".into(), "order.completed".into()).into(),
            ("total".into(), PropertyValue::Int(500)).into(),
            ("schemaVersion".into(), "3".into()).into(),
        ];
        let needs_session = target_requires_session(&app.connections, &dialog.target);
        let batch = app
            .composer
            .submit_for_test(needs_session)
            .expect("submit topic batch");
        app.apply_submitted_messages(&batch).expect("publish batch");

        for (name, previous) in sub_names.iter().zip(before_subs) {
            let src = MessageSource::main(EntityPath::Subscription {
                topic: "order-events".to_owned(),
                name: (*name).to_owned(),
            });
            if *name == "notifications" {
                assert_eq!(app.messages[&src].len(), previous);
            } else {
                assert_eq!(app.messages[&src].len(), previous + 1);
                assert_eq!(
                    app.messages[&src]
                        .last()
                        .and_then(|msg| msg.subject.as_deref()),
                    Some("order.broadcast")
                );
            }
        }
    }

    #[test]
    fn demo_app_resend_prefill_park_reopen_and_session_validation() {
        use sift_backend::MessageSource;
        use sift_ui::state::AppAction;

        use crate::app::{DEMO_NAMESPACE, DemoApp};

        let mut app = DemoApp::seeded();
        let dlq_source = MessageSource::dead_letter(EntityPath::Queue("orders".to_owned()));
        let dlq_msg = app.messages[&dlq_source][0].clone();
        assert!(dlq_msg.dead_letter_reason.is_some());

        app.run_action(AppAction::OpenSendDialog {
            ns: DEMO_NAMESPACE,
            target: EntityPath::Queue("orders".to_owned()),
            prefill: Some(Box::new(dlq_msg.to_outbound())),
        });
        let dialog = app.composer.dialog_mut().expect("resend composer open");
        assert!(dialog.message_id.is_empty(), "resend clears message id");
        assert_eq!(dialog.subject, dlq_msg.subject.clone().unwrap_or_default());
        assert_eq!(
            dialog.correlation_id,
            dlq_msg.correlation_id.clone().unwrap_or_default()
        );
        assert_eq!(
            dialog.build_message().unwrap().application_properties,
            dlq_msg.application_properties
        );
        assert!(dialog.body.contains("ORD-"));

        // A second destination can open batch preflight without taking the parked draft.
        app.composer.dialog_mut().expect("dialog").subject = "edited.resend".to_owned();
        app.composer.park_for_test();
        assert!(app.composer.is_parked());
        let recovery = EntityPath::Queue("payment-capture".to_owned());
        app.run_action(AppAction::OpenSendDialog {
            ns: DEMO_NAMESPACE,
            target: recovery.clone(),
            prefill: None,
        });
        assert_eq!(
            app.composer.dialog().expect("batch preflight").target,
            recovery
        );
        assert!(app.composer.is_parked());
        app.composer.reopen();
        let draft = app.composer.dialog().expect("reopened");
        assert_eq!(draft.target, dlq_source.entity);
        assert_eq!(draft.subject, "edited.resend");

        // Submit the reopened draft, then verify session-enabled queue validation.
        let batch = app.composer.submit_for_test(false).expect("submit resend");
        app.apply_submitted_messages(&batch).expect("publish batch");

        app.run_action(AppAction::OpenSendDialog {
            ns: DEMO_NAMESPACE,
            target: EntityPath::Queue("session-work".to_owned()),
            prefill: None,
        });
        let needs_session = target_requires_session(
            &app.connections,
            &EntityPath::Queue("session-work".to_owned()),
        );
        assert!(needs_session);
        assert!(app.composer.submit_for_test(needs_session).is_err());
        app.composer.dialog_mut().expect("dialog").session_id = "order-1042".to_owned();
        let batch = app
            .composer
            .submit_for_test(needs_session)
            .expect("session submit succeeds");
        app.apply_submitted_messages(&batch).expect("publish batch");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn demo_app_export_import_template_and_send_end_to_end() {
        use sift_backend::MessageSource;
        use sift_ui::state::AppAction;

        use crate::app::{DEMO_NAMESPACE, DemoApp};

        let mut app = DemoApp::seeded();
        let orders_source = MessageSource::main(EntityPath::Queue("orders".to_owned()));
        let payments_source = MessageSource::main(EntityPath::Queue("payment-capture".to_owned()));
        let selected = app.messages[&orders_source][0].clone();

        // Save both body and reusable template from the inspected message.
        app.run_action(AppAction::SaveMessageBody(Box::new(selected.clone())));
        app.run_action(AppAction::SaveMessageTemplate(Box::new(selected.clone())));
        let downloads = app.composer.take_test_downloads();
        assert_eq!(downloads.len(), 2);
        assert_eq!(downloads[0].file_name, "msg-000001.json");
        assert_eq!(downloads[0].bytes, selected.body.bytes);
        assert_eq!(downloads[1].file_name, "msg-000001.sift-message.json");
        let template_bytes = downloads[1].bytes.clone();

        // Open composer on payment-capture, import template, edit it, and send.
        app.run_action(AppAction::OpenSendDialog {
            ns: DEMO_NAMESPACE,
            target: EntityPath::Queue("payment-capture".to_owned()),
            prefill: None,
        });
        let generation = app.composer.generation();
        app.composer.enqueue_test_upload(
            generation,
            UploadKind::Template,
            "msg-000001.sift-message.json",
            Ok(template_bytes),
        );
        let notice = app.composer.poll_uploads().expect("template loaded");
        assert!(notice.contains("msg-000001.sift-message.json"));

        let dialog = app.composer.dialog_mut().expect("composer open");
        assert_eq!(dialog.message_id, "msg-000001");
        dialog.message_id = "imported-payment-1".to_owned();
        dialog.subject = "payment.imported".to_owned();

        let before = app.messages[&payments_source].len();
        let batch = app.composer.submit_for_test(false).expect("send imported");
        app.apply_submitted_messages(&batch).expect("publish batch");

        assert_eq!(app.messages[&payments_source].len(), before + 1);
        let sent = app.messages[&payments_source].last().expect("sent message");
        assert_eq!(sent.message_id.as_deref(), Some("imported-payment-1"));
        assert_eq!(sent.subject.as_deref(), Some("payment.imported"));
        assert_eq!(sent.body.bytes, selected.body.bytes);
        assert_eq!(sent.application_properties, selected.application_properties);
        assert_eq!(sent.reply_to_session_id, selected.reply_to_session_id);
    }
}
