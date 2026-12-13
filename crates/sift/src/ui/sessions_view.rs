//! Session workspace: retained receiver, lock renewal and message settlement.

use sift_backend::{Disposition, SessionStateTarget};
#[cfg(not(target_arch = "wasm32"))]
use sift_backend::{MessageSource, NamespaceId};
use sift_core::message::MessageState;

use crate::icons::{Icon, icon};
use crate::state::{AppAction, LockCountdown, MessagesView, SessionEffect, SessionsView};
use crate::ui::messages_view::{inspect_message, send_target};
use crate::ui::payload_inspector::InspectionSource;

#[allow(clippy::too_many_lines)] // toolbar + state view + message list read best together
pub(super) fn show(
    ui: &mut egui::Ui,
    origin: InspectionSource<'_>,
    view: &mut SessionsView,
    can_pin_rule_sample: bool,
    saved_profile: Option<&sift_core::config::NamespaceProfile>,
    actions: &mut Vec<AppAction>,
) {
    let InspectionSource { ns, source, .. } = origin;
    let now = time::OffsetDateTime::now_utc();
    if view
        .snapshot
        .as_ref()
        .is_some_and(|snapshot| snapshot.lock_expired(now))
    {
        view.error =
            Some("The session lock expired. Accept the session again to continue.".to_owned());
        actions.push(AppAction::ReleaseSession {
            ns,
            source: source.clone(),
        });
    }
    // Repaint the countdown even when no backend event arrives.
    if view.snapshot.is_some() {
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_secs(1));
    }
    ui.horizontal_wrapped(|ui| {
        if view.loading {
            ui.spinner();
        } else if ui
            .button(format!("{} Accept next session", icon(Icon::MailOpen)))
            .on_hover_text("Accept and hold the next session, then peek its messages")
            .clicked()
        {
            actions.push(AppAction::BrowseSession {
                ns,
                source: source.clone(),
                session_id: None,
                count: view.fetch_count,
            });
        }
        ui.separator();
        ui.label("Session id:");
        ui.add(
            egui::TextEdit::singleline(&mut view.session_id_input)
                .hint_text("named session")
                .desired_width(160.0),
        );
        if (view.snapshot.is_some() || view.loading) && ui.button("Release session").clicked() {
            actions.push(AppAction::ReleaseSession {
                ns,
                source: source.clone(),
            });
        }
        if !view.loading
            && !view.session_id_input.is_empty()
            && ui.button("Accept this session").clicked()
        {
            actions.push(AppAction::BrowseSession {
                ns,
                source: source.clone(),
                session_id: Some(view.session_id_input.clone()),
                count: view.fetch_count,
            });
        }
        ui.add(
            egui::DragValue::new(&mut view.fetch_count)
                .range(1..=1000)
                .prefix("count: "),
        );
    });

    if let Some(error) = &view.error {
        ui.colored_label(ui.visuals().error_fg_color, error);
    }
    if let Some(receipt) = &view.settlement_receipt {
        ui.horizontal_wrapped(|ui| {
            ui.strong(format!("{} #{}", receipt.disposition, receipt.sequence));
            ui.label(&receipt.session_id);
            ui.label(receipt.effect.label());
        });
    }
    ui.separator();

    let Some(snapshot) = &view.snapshot else {
        if let Some(recovery) = &view.recovery {
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.strong(recovery.end.label());
                    ui.label(source.to_string());
                    ui.monospace(&recovery.session_id);
                });
                if let Some(sequence) = recovery.sequence {
                    ui.label(format!("Last sequence: {sequence}"));
                }
                ui.weak("Accept the session again before retrieving or settling deliveries.");
                if ui.button("Use recovery details").clicked() {
                    view.session_id_input.clone_from(&recovery.session_id);
                    if let Some(sequence) = recovery.sequence {
                        view.deferred_sequence_input = sequence.to_string();
                    }
                }
            });
        }
        let lookup = MessagesView::sequence(&view.deferred_sequence_input);
        if let Some(sequence) = lookup {
            ui.label(format!("Deferred lookup: {sequence}"));
            ui.add_enabled(false, egui::Button::new("Retrieve by sequence"));
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(profile) = saved_profile
            && view.matches_endpoint(profile)
            && let Some(sequence) =
                lookup.or_else(|| view.recovery.as_ref().and_then(|saved| saved.sequence))
            && let Some(command) = peek_command(profile.id, source, sequence)
        {
            egui::CollapsingHeader::new("Preview CLI inspection").show(ui, |ui| {
                ui.monospace(&command);
                ui.weak("Copy only. Reads message metadata across sessions in schema v1 JSONL. No payload, lock acquisition, session state, or lease transfer.");
                if ui.button("Copy command").clicked() {
                    ui.ctx().copy_text(command);
                }
            });
        }
        #[cfg(target_arch = "wasm32")]
        let _ = saved_profile;
        ui.add_space(8.0);
        ui.label(
            egui::RichText::new(
                "Accept a session to inspect it. Receive messages to settle them while holding the session lock.",
            )
            .weak(),
        );
        view.state_editor.retained_draft(ui);
        return;
    };
    let active = !snapshot.lock_expired(now) && !view.loading;

    ui.horizontal_wrapped(|ui| {
        ui.label("Session:");
        ui.monospace(&snapshot.session_id);
        ui.weak(source.to_string());
        if ui
            .small_button(icon(Icon::Copy))
            .on_hover_text("Copy id")
            .clicked()
        {
            ui.ctx().copy_text(snapshot.session_id.clone());
        }
        match LockCountdown::at(snapshot.locked_until, now) {
            LockCountdown::Remaining(seconds) => {
                ui.label(format!("Shared session lock: {seconds}s remaining"));
            }
            LockCountdown::Expired => {
                ui.colored_label(ui.visuals().error_fg_color, "Session lock expired");
            }
        }
        if ui
            .add_enabled(active, egui::Button::new("Renew session lock"))
            .on_hover_text("Renew the one lease shared by this session's received messages.")
            .clicked()
        {
            actions.push(AppAction::RenewSession {
                ns,
                source: source.clone(),
                lease_id: snapshot.lease_id,
                lock_token: None,
            });
        }
        if ui
            .add_enabled(active, egui::Button::new("Receive (peek-lock)"))
            .clicked()
        {
            actions.push(AppAction::ReceiveSession {
                ns,
                source: source.clone(),
                lease_id: snapshot.lease_id,
                count: view.fetch_count,
                sequence_numbers: Vec::new(),
            });
        }
    });
    ui.horizontal_wrapped(|ui| {
        super::messages_view::sequence_field(ui, &mut view.deferred_sequence_input);
        let sequence = MessagesView::sequence(&view.deferred_sequence_input);
        if ui
            .add_enabled(
                active && sequence.is_some(),
                egui::Button::new("Retrieve by sequence"),
            )
            .clicked()
            && let Some(sequence) = sequence
        {
            actions.push(AppAction::ReceiveSession {
                ns,
                source: source.clone(),
                lease_id: snapshot.lease_id,
                count: 1,
                sequence_numbers: vec![sequence],
            });
        }
    });
    view.state_editor.show(
        ui,
        &SessionStateTarget {
            ns,
            source: source.clone(),
            lease_id: snapshot.lease_id,
            session_id: snapshot.session_id.clone(),
        },
        &snapshot.state,
        active,
        actions,
    );
    if !view.deferred.is_empty() {
        ui.horizontal_wrapped(|ui| {
            ui.label(format!("Deferred sequence numbers: {:?}", view.deferred));
            if ui
                .add_enabled(active, egui::Button::new("Receive deferred"))
                .clicked()
            {
                actions.push(AppAction::ReceiveSession {
                    ns,
                    source: source.clone(),
                    lease_id: snapshot.lease_id,
                    count: view.fetch_count,
                    sequence_numbers: view.deferred.clone(),
                });
            }
        });
    }
    ui.collapsing("Dead-letter details", |ui| {
        ui.horizontal(|ui| {
            ui.label("Reason:");
            ui.text_edit_singleline(&mut view.dead_letter_reason);
        });
        ui.horizontal(|ui| {
            ui.label("Description:");
            ui.text_edit_singleline(&mut view.dead_letter_description);
        });
    });
    ui.separator();

    ui.label(
        egui::RichText::new(format!("{} message(s) in session", snapshot.messages.len())).strong(),
    );
    view.selected_sequence = view.selected_sequence.filter(|&sequence| {
        snapshot
            .messages
            .iter()
            .any(|row| row.sequence_number == sequence)
    });
    let list_height = if view.selected_sequence.is_some() {
        (ui.available_height() * 0.38).clamp(74.0, 250.0)
    } else {
        ui.available_height()
    };
    egui::ScrollArea::vertical()
        .id_salt("session-message-list")
        .max_height(list_height)
        .auto_shrink([false, false])
        .show(ui, |ui| {
            for message in &snapshot.messages {
                egui::Frame::group(ui.style())
                    .inner_margin(egui::Margin::same(6))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let sequence = message.sequence_number;
                            let selected = view.selected_sequence == Some(sequence);
                            if ui
                                .selectable_label(selected, format!("#{sequence}"))
                                .clicked()
                            {
                                view.selected_sequence = (!selected).then_some(sequence);
                                ui.ctx().request_repaint();
                            }
                            if let Some(subject) = &message.subject {
                                ui.label(subject);
                            }
                            ui.label(
                                egui::RichText::new(message.body.format.label())
                                    .weak()
                                    .small(),
                            );
                        });
                        if let Some(token) = &message.lock_token {
                            let row_deadline = message
                                .locked_until
                                .filter(|until| *until != snapshot.locked_until);
                            let countdown = row_deadline.map(|until| LockCountdown::at(until, now));
                            let lock_active = !snapshot.lock_expired(now)
                                && countdown != Some(LockCountdown::Expired);
                            ui.horizontal_wrapped(|ui| {
                                ui.label(if view.pending_message.as_ref() == Some(token) {
                                    "Settlement pending"
                                } else {
                                    "Held on this session"
                                });
                                if let Some(LockCountdown::Remaining(seconds)) = countdown {
                                    ui.label(format!("Row lock constraint: {seconds}s remaining"));
                                }
                                if !lock_active {
                                    ui.colored_label(
                                        ui.visuals().error_fg_color,
                                        "Lock expired. Receive again.",
                                    );
                                }
                                for (label, disposition) in [
                                    ("Complete", Disposition::Complete),
                                    ("Abandon", Disposition::Abandon),
                                    ("Defer", Disposition::Defer),
                                    (
                                        "Dead-letter",
                                        Disposition::DeadLetter {
                                            reason: (!view.dead_letter_reason.is_empty())
                                                .then(|| view.dead_letter_reason.clone()),
                                            description: (!view.dead_letter_description.is_empty())
                                                .then(|| view.dead_letter_description.clone()),
                                        },
                                    ),
                                ] {
                                    if ui
                                        .add_enabled(
                                            lock_active && !view.loading,
                                            egui::Button::new(label),
                                        )
                                        .clicked()
                                    {
                                        actions.push(AppAction::SettleSessionMessage {
                                            ns,
                                            source: source.clone(),
                                            lease_id: snapshot.lease_id,
                                            lock_token: token.clone(),
                                            disposition,
                                        });
                                    }
                                }
                            });
                        } else {
                            let receipt = view.settlement_receipt.as_ref().filter(|receipt| {
                                receipt.session_id == snapshot.session_id
                                    && receipt.sequence == message.sequence_number
                                    && receipt.effect == SessionEffect::Unknown
                            });
                            ui.weak(if receipt.is_some() {
                                "Delivery no longer held. Reconcile before retrying."
                            } else {
                                "Peeked. Receive this message before settling it."
                            });
                            if message.state == MessageState::Deferred
                                && ui
                                    .add_enabled(
                                        active,
                                        egui::Button::new("Retrieve deferred message"),
                                    )
                                    .clicked()
                            {
                                view.deferred_sequence_input = message.sequence_number.to_string();
                                actions.push(AppAction::ReceiveSession {
                                    ns,
                                    source: source.clone(),
                                    lease_id: snapshot.lease_id,
                                    count: 1,
                                    sequence_numbers: vec![message.sequence_number],
                                });
                            }
                        }
                    });
            }
        });
    if let Some(message) = snapshot
        .messages
        .iter()
        .find(|row| Some(row.sequence_number) == view.selected_sequence)
    {
        ui.separator();
        ui.horizontal_wrapped(|ui| {
            ui.strong(format!("Selected: #{}", message.sequence_number));
            if ui
                .button(format!("{} Resend…", icon(Icon::Send)))
                .on_hover_text("Compose a new message from this one")
                .clicked()
            {
                actions.push(AppAction::OpenSendDialog {
                    ns,
                    target: send_target(source),
                    prefill: Some(Box::new(message.to_outbound())),
                });
            }
        });
        ui.push_id(("session-inspector", snapshot.lease_id), |ui| {
            inspect_message(
                ui,
                origin,
                message,
                view.body_generation,
                &mut view.inspector,
                can_pin_rule_sample,
                actions,
            );
        });
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn peek_command(profile: NamespaceId, source: &MessageSource, sequence: i64) -> Option<String> {
    use sift_backend::{EntityPath, MessageSubQueue, ReplayTarget};

    if source.sub_queue != MessageSubQueue::Main {
        return None;
    }
    // Restrict copied shell text to plain names accepted on both platforms.
    let address = match &source.entity {
        EntityPath::Queue(queue) if ReplayTarget::valid_entity(&source.entity) => {
            format!("--queue={queue}")
        }
        EntityPath::Subscription { topic, name }
            if !name.contains('/')
                && ReplayTarget::valid_entity(&EntityPath::Topic(topic.clone()))
                && ReplayTarget::valid_entity(&EntityPath::Queue(name.clone())) =>
        {
            format!("--topic={topic} --subscription={name}")
        }
        _ => return None,
    };
    Some(format!(
        "sift-cli message peek --profile {profile} {address} --source main --from-sequence {sequence} --limit 5 --output jsonl"
    ))
}

#[cfg(test)]
mod session_tests {
    use super::*;
    use sift_backend::{EntityPath, MessageSource, NamespaceId, SessionSnapshot};

    #[test]
    fn subscription_inspection_copies_only_main_metadata() {
        let profile = NamespaceId::new_v4();
        let mut source = MessageSource::main(EntityPath::Subscription {
            topic: "events".into(),
            name: "fulfillment".into(),
        });
        let sequence = 9_007_199_254_740_993;
        assert_eq!(
            peek_command(profile, &source, sequence),
            Some(format!(
                "sift-cli message peek --profile {profile} --topic=events --subscription=fulfillment --source main --from-sequence {sequence} --limit 5 --output jsonl"
            ))
        );
        for scope in [
            sift_backend::MessageSubQueue::DeadLetter,
            sift_backend::MessageSubQueue::TransferDeadLetter,
        ] {
            source.sub_queue = scope;
            assert!(peek_command(profile, &source, sequence).is_none());
        }
    }

    #[test]
    fn expired_session_requests_release_without_waiting_for_backend_error() {
        let ns = NamespaceId::new_v4();
        let source = MessageSource::main(EntityPath::Queue("orders".into()));
        let mut view = SessionsView::new(10);
        view.snapshot = Some(SessionSnapshot {
            lease_id: uuid::Uuid::new_v4(),
            session_id: "customer".into(),
            state: sift_backend::SessionState::Missing,
            messages: Vec::new(),
            locked_until: time::OffsetDateTime::now_utc() - time::Duration::seconds(1),
        });
        let mut actions = Vec::new();
        let ctx = egui::Context::default();
        let _ = ctx.run_ui(egui::RawInput::default(), |ui| {
            show(
                ui,
                InspectionSource {
                    ns,
                    source: &source,
                    profile_name: "Test",
                    environment: None,
                },
                &mut view,
                true,
                None,
                &mut actions,
            );
        });
        assert!(actions.iter().any(|action| matches!(action, AppAction::ReleaseSession { ns: action_ns, source: action_source } if *action_ns == ns && *action_source == source)));
        assert!(
            view.error
                .as_deref()
                .expect("visible lock expiry")
                .contains("expired")
        );
    }
}
