//! Session workspace: retained receiver, lock renewal and message settlement.

use sift_backend::{Disposition, SessionStateTarget};
use sift_core::message::MessageState;

use crate::icons::{Icon, icon};
use crate::state::{AppAction, LockCountdown, MessagesView, SessionsView};
use crate::ui::messages_view::{inspect_message, send_target};
use crate::ui::payload_inspector::InspectionSource;

#[allow(clippy::too_many_lines)] // toolbar + state view + message list read best together
pub(super) fn show(
    ui: &mut egui::Ui,
    origin: InspectionSource<'_>,
    view: &mut SessionsView,
    can_pin_rule_sample: bool,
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
        let named = view.session_id_input.trim().to_owned();
        if !view.loading && !named.is_empty() && ui.button("Accept this session").clicked() {
            actions.push(AppAction::BrowseSession {
                ns,
                source: source.clone(),
                session_id: Some(named),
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
    ui.separator();

    let Some(snapshot) = &view.snapshot else {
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
        if ui
            .small_button(icon(Icon::Copy))
            .on_hover_text("Copy id")
            .clicked()
        {
            ui.ctx().copy_text(snapshot.session_id.clone());
        }
        match LockCountdown::at(snapshot.locked_until, now) {
            LockCountdown::Remaining(seconds) => {
                ui.label(format!("Session lock: {seconds}s remaining"));
            }
            LockCountdown::Expired => {
                ui.colored_label(ui.visuals().error_fg_color, "Session lock expired");
            }
        }
        if ui
            .add_enabled(active, egui::Button::new("Renew session lock"))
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
                            if ui.selectable_label(selected, format!("#{sequence}")).clicked() {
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
                            let countdown = LockCountdown::for_message(message, now);
                            let lock_active = !snapshot.lock_expired(now)
                                && countdown != Some(LockCountdown::Expired);
                            ui.horizontal_wrapped(|ui| {
                                if let Some(LockCountdown::Remaining(seconds)) = countdown {
                                    ui.label(format!(
                                        "Shared session lock: {seconds}s remaining"
                                    ));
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
                                if ui
                                    .add_enabled(
                                        lock_active && !view.loading,
                                        egui::Button::new("Renew lock"),
                                    )
                                    .on_hover_text("Session messages share one lock. Renewal keeps every received message locked.")
                                    .clicked()
                                {
                                    actions.push(AppAction::RenewSession {
                                        ns,
                                        source: source.clone(),
                                        lease_id: snapshot.lease_id,
                                        lock_token: Some(token.clone()),
                                    });
                                }
                            });
                        } else {
                            ui.label(
                                egui::RichText::new(
                                    "Peeked. Receive this message before settling it.",
                                )
                                .weak(),
                            );
                            if message.state == MessageState::Deferred
                                && ui.add_enabled(active, egui::Button::new("Retrieve deferred message")).clicked()
                            {
                                actions.push(AppAction::ReceiveSession {
                                    ns, source: source.clone(), lease_id: snapshot.lease_id,
                                    count: 1, sequence_numbers: vec![message.sequence_number],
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

#[cfg(test)]
mod session_tests {
    use super::*;
    use sift_backend::{EntityPath, MessageSource, NamespaceId, SessionSnapshot};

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
