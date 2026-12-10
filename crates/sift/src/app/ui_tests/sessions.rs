use super::*;
use sift_backend::{BackendError, SessionSnapshot, SessionState, SessionStateError};
use sift_core::message::PropertyValue;

fn held_session(ui: &mut Desktop, messages: Vec<SiftMessage>) -> SessionStateTarget {
    let target = SessionStateTarget {
        ns: FIRST,
        source: message_source(false),
        session_id: "order-batch".into(),
        lease_id: Uuid::from_u128(42),
    };
    let tab = ui.app.tab_state(&scoped_queue(FIRST));
    if let Loadable::Loaded(EntityInfo::Queue(queue)) = &mut tab.info {
        queue.properties.requires_session = true;
    }
    ui.idle();
    ui.button("Sessions");
    let session = &mut ui.app.tab_state(&scoped_queue(FIRST)).sessions;
    session.replace_snapshot(SessionSnapshot {
        lease_id: target.lease_id,
        session_id: target.session_id.clone(),
        locked_until: time::OffsetDateTime::now_utc() + time::Duration::minutes(5),
        state: SessionState::Missing,
        messages,
    });
    ui.idle();
    target
}

#[test]
fn session_inspector_finds_the_full_payload_and_keeps_selection_on_deferred_receive() {
    let mut ui = Desktop::new();
    let mut row = locked_message(101, "session-message", Uuid::from_u128(101));
    let body = format!("{}tail-token\n", "order line\n".repeat(5_000));
    row.body = sift_core::body::decode(body.into_bytes());
    row.lock_token = None;
    row.locked_until = None;
    row.state = MessageState::Deferred;
    row.application_properties
        .push(("attempt".into(), PropertyValue::Long(7)));
    let target = held_session(&mut ui, vec![row.clone()]);
    ui.button("#101");
    assert!(ui.node(Role::Label, "Selected: #101").is_some());
    assert!(ui.node(Role::Label, "attempt").is_some());
    assert!(ui.node(Role::Label, "Long").is_some());
    ui.click(Role::TextInput, "Find in body");
    ui.frame(vec![InputEvent::Text("tail-token".into())]);
    ui.idle();
    assert!(ui.node(Role::Label, "1 / 1").is_some());
    ui.button("Pin for compare");
    assert!(ui.node(Role::Button, "Compare").is_some());

    ui.click(Role::TextInput, "Sequence number");
    ui.frame(vec![InputEvent::Text("101".into())]);
    ui.idle();
    ui.button("Retrieve by sequence");
    let Command::ReceiveSession {
        req,
        ns,
        source,
        lease_id,
        sequence_numbers,
        ..
    } = ui.one_command()
    else {
        panic!("expected a sequence-scoped session receive");
    };
    assert_eq!(
        (ns, &source, lease_id),
        (FIRST, &target.source, target.lease_id)
    );
    assert_eq!(sequence_numbers, [101]);
    row.lock_token = Some("fresh lock".into());
    let snapshot = ui.app.open_entities[&scoped_queue(FIRST)]
        .sessions
        .snapshot
        .as_ref()
        .expect("held session");
    ui.events
        .send(Event::Session {
            req,
            ns,
            source,
            result: Ok(SessionSnapshot {
                messages: vec![row],
                ..snapshot.clone()
            }),
        })
        .expect("session response");
    ui.idle();
    assert!(ui.node(Role::Label, "Selected: #101").is_some());
    assert!(ui.node(Role::Button, "Complete").is_some());
    assert!(ui.node(Role::Button, "Renew lock").is_some());
    ui.button(&format!("{} Resend…", icon(Icon::Send)));
    assert!(ui.app.send_dialog.is_some());
}

#[test]
fn session_state_write_keeps_binary_draft_until_confirmed_and_requires_read_after_uncertainty() {
    let mut ui = Desktop::new();
    let target = held_session(&mut ui, Vec::new());
    ui.app.connections[0].environment = Some(ProfileEnvironment::Prod);
    ui.button("Session state");
    ui.button("Edit state");
    ui.button("Base64");
    ui.click(Role::MultilineTextInput, "Session state draft");
    ui.frame(vec![InputEvent::Text("AP+A".into())]);
    ui.idle();
    ui.button("Review set");
    ui.assert_no_commands();
    ui.button("Apply state change");
    ui.assert_no_commands();
    let confirm = "Set session state";
    assert!(
        ui.node(Role::Button, confirm)
            .expect("Production gate")
            .is_disabled()
    );
    ui.type_confirmation(&target.session_id, "ORDER-BATCH");
    assert!(
        ui.node(Role::Button, confirm)
            .expect("case-sensitive gate")
            .is_disabled()
    );
    ui.type_confirmation(&target.session_id, &target.session_id);
    ui.button(confirm);
    let Command::SessionState {
        req,
        target: sent,
        change: Some(SessionStateChange::Set(bytes)),
    } = ui.one_command()
    else {
        panic!("expected confirmed state write");
    };
    assert_eq!(sent, target);
    assert_eq!(bytes.as_ref(), [0, 255, 128]);

    ui.events
        .send(Event::SessionState {
            req,
            target: target.clone(),
            result: Err(SessionStateError {
                error: BackendError::new("connection reset"),
                outcome_unknown: true,
            }),
        })
        .expect("uncertain result");
    ui.idle();
    assert_eq!(
        ui.node(Role::MultilineTextInput, "Session state draft")
            .expect("kept draft")
            .value(),
        Some("AP+A")
    );
    assert!(
        ui.node(Role::Button, "Review set")
            .expect("set review")
            .is_disabled()
    );
    ui.assert_no_commands();
    ui.button("Read state");
    let Command::SessionState {
        req,
        target: read,
        change: None,
    } = ui.one_command()
    else {
        panic!("expected state read");
    };
    assert_eq!(read, target);
    ui.events
        .send(Event::SessionState {
            req,
            target: read,
            result: Ok(SessionState::Present(bytes)),
        })
        .expect("read response");
    ui.idle();
    assert!(ui.node(Role::Label, "Session state: 3 bytes").is_some());
}

#[test]
fn clear_preserves_the_unsubmitted_set_draft() {
    let mut ui = Desktop::new();
    let target = held_session(&mut ui, Vec::new());
    ui.app.connections[0].environment = Some(ProfileEnvironment::Dev);
    ui.button("Session state");
    ui.button("Edit state");
    ui.click(Role::MultilineTextInput, "Session state draft");
    ui.frame(vec![InputEvent::Text("future state".into())]);
    ui.idle();
    ui.button("Review clear");
    ui.button("Apply state change");
    let Command::SessionState {
        req,
        target: sent,
        change: Some(SessionStateChange::Clear),
    } = ui.one_command()
    else {
        panic!("expected confirmed clear")
    };
    assert_eq!(sent, target);
    ui.events
        .send(Event::SessionState {
            req,
            target,
            result: Ok(SessionState::Missing),
        })
        .expect("clear acknowledgement");
    ui.idle();
    assert_eq!(
        ui.node(Role::MultilineTextInput, "Session state draft")
            .expect("clear kept the Set draft")
            .value(),
        Some("future state")
    );
}

#[test]
fn late_state_write_result_does_not_update_the_replacement_lease() {
    let mut ui = Desktop::new();
    let target = held_session(&mut ui, Vec::new());
    ui.app.connections[0].environment = Some(ProfileEnvironment::Dev);
    ui.button("Session state");
    ui.button("Review clear");
    ui.button("Apply state change");
    let Command::SessionState {
        req, target: sent, ..
    } = ui.one_command()
    else {
        panic!("expected state write")
    };
    assert_eq!(sent, target);

    ui.button("Release session");
    assert!(
        matches!(ui.one_command(), Command::ReleaseSession { lease_id, .. } if lease_id == target.lease_id)
    );
    let replacement = SessionState::Present(b"replacement".as_slice().into());
    ui.app
        .tab_state(&scoped_queue(FIRST))
        .sessions
        .replace_snapshot(SessionSnapshot {
            lease_id: Uuid::from_u128(43),
            session_id: target.session_id.clone(),
            locked_until: time::OffsetDateTime::now_utc() + time::Duration::minutes(5),
            state: replacement.clone(),
            messages: Vec::new(),
        });
    ui.events
        .send(Event::SessionState {
            req,
            target,
            result: Ok(SessionState::Missing),
        })
        .expect("late success");
    ui.idle();
    assert!(!ui.app.pending_session_writes.contains_key(&req));
    assert!(ui.nodes.iter().filter_map(control_text).any(|label| {
        label.contains("State change confirmed") && label.contains("East (orders-east)")
    }));
    assert_eq!(
        ui.app.open_entities[&scoped_queue(FIRST)]
            .sessions
            .snapshot
            .as_ref()
            .expect("replacement lease")
            .state,
        replacement
    );
}

#[test]
fn expired_preview_and_other_namespace_cannot_submit_state() {
    let mut ui = Desktop::new();
    let target = held_session(&mut ui, Vec::new());
    ui.app.connections[0].environment = Some(ProfileEnvironment::Prod);
    ui.button("Session state");
    ui.button("Review clear");
    ui.button("Apply state change");
    let expired = time::OffsetDateTime::UNIX_EPOCH;
    ui.app
        .tab_state(&scoped_queue(FIRST))
        .sessions
        .snapshot
        .as_mut()
        .expect("held")
        .locked_until = expired;
    // Submit the already-open confirmation after the lease has expired.
    ui.type_confirmation(&target.session_id, &target.session_id);
    ui.button("Clear session state");
    assert!(
        matches!(ui.one_command(), Command::ReleaseSession { ns: FIRST, lease_id, .. }
        if lease_id == target.lease_id)
    );

    ui.app
        .run_action(AppAction::ReadSessionState(SessionStateTarget {
            ns: SECOND,
            ..target
        }));
    ui.assert_no_commands();
}
