use super::*;
use sift_backend::{MessageSubQueue, SessionSnapshot};

fn peek_row(sequence: i64) -> SiftMessage {
    let mut row = locked_message(sequence, "peeked", Uuid::nil());
    row.lock_token = None;
    row.locked_until = None;
    row
}

fn peek_result(ui: &Desktop, from: Option<i64>, rows: Vec<SiftMessage>) -> MessageSource {
    let Command::PeekMessages {
        req,
        ns,
        source,
        from_seq,
        ..
    } = ui.one_command()
    else {
        panic!("expected a peek");
    };
    assert_eq!((ns, from_seq), (FIRST, from));
    ui.events
        .send(Event::Messages {
            req,
            ns,
            source: source.clone(),
            from_seq,
            received: false,
            result: Ok(rows),
        })
        .unwrap();
    source
}

#[test]
fn explicit_peek_replaces_then_load_more_keeps_selection_on_main_and_dlq() {
    for (page, dead_letter) in [("Messages", false), ("Dead-letter (0)", true)] {
        let mut ui = Desktop::new();
        let scoped = scoped_queue(FIRST);
        ui.button(page);
        let view = ui
            .app
            .open_entities
            .get_mut(&scoped)
            .unwrap()
            .view_mut(message_source(dead_letter).sub_queue);
        view.rows = vec![peek_row(1)];
        ui.idle();
        ui.button("By sequence…");
        ui.type_confirmation("Sequence number", "104");
        ui.button("Peek from sequence");
        assert_eq!(
            peek_result(&ui, Some(104), vec![peek_row(105)]),
            message_source(dead_letter)
        );
        ui.idle();
        assert!(
            ui.node(
                Role::Label,
                "Sequence #104 was not returned; showing later messages."
            )
            .is_some()
        );
        ui.click(Role::Label, "105");
        ui.button("Load more");
        assert_eq!(
            peek_result(&ui, Some(106), vec![peek_row(106)]),
            message_source(dead_letter)
        );
        ui.idle();
        let view = ui
            .app
            .open_entities
            .get_mut(&scoped)
            .unwrap()
            .view_mut(message_source(dead_letter).sub_queue);
        assert_eq!(
            view.rows
                .iter()
                .map(|row| row.sequence_number)
                .collect::<Vec<_>>(),
            [105, 106]
        );
        assert_eq!(view.selected, Some(0));
    }
}

#[test]
fn retrieve_external_deferred_upgrades_the_selected_row_and_reports_missing() {
    let mut ui = Desktop::new();
    let scoped = scoped_queue(FIRST);
    ui.button("Messages");
    ui.button(&format!("{} Peek from front", icon(Icon::Search)));
    let mut deferred = peek_row(104);
    deferred.state = MessageState::Deferred;
    peek_result(&ui, None, vec![deferred.clone(), peek_row(105)]);
    ui.idle();
    ui.click(Role::Label, "104");
    ui.button("Retrieve selected deferred");
    let Command::ReceiveDeferred {
        req,
        ns,
        source,
        sequence_numbers,
    } = ui.one_command()
    else {
        panic!("expected deferred receive");
    };
    assert_eq!(
        (ns, &source, sequence_numbers.as_slice()),
        (FIRST, &message_source(false), &[104][..])
    );
    deferred.lock_token = Some(Uuid::from_u128(104).to_string());
    ui.events
        .send(Event::Messages {
            req,
            ns,
            source,
            from_seq: None,
            received: true,
            result: Ok(vec![deferred]),
        })
        .unwrap();
    ui.idle();
    let view = &ui.app.open_entities[&scoped].main;
    assert_eq!(view.selected, Some(0));
    assert!(view.rows[0].lock_token.is_some());
    assert_eq!(view.next_seq(), Some(106));

    ui.button("By sequence…");
    ui.type_confirmation("Sequence number", "700");
    ui.button("Retrieve by sequence");
    let Command::ReceiveDeferred {
        req,
        ns,
        source,
        sequence_numbers,
    } = ui.one_command()
    else {
        panic!("expected manual deferred receive");
    };
    assert_eq!(sequence_numbers, [700]);
    ui.events
        .send(Event::Messages {
            req,
            ns,
            source,
            from_seq: None,
            received: true,
            result: Ok(vec![]),
        })
        .unwrap();
    ui.idle();
    assert!(
        ui.node(
            Role::Label,
            "No deferred message was returned for sequence #700."
        )
        .is_some()
    );
    assert_eq!(ui.app.open_entities[&scoped].main.selected, Some(0));
}

#[test]
fn transfer_dead_letters_have_an_independent_read_only_source() {
    let mut ui = Desktop::new();
    let scoped = scoped_queue(FIRST);
    ui.app
        .open_entities
        .get_mut(&scoped)
        .unwrap()
        .dead_letter
        .rows = vec![peek_row(9)];
    ui.idle();
    ui.button("Transfer dead-letter (—)");
    ui.button(&format!("{} Peek from front", icon(Icon::Search)));
    let source = peek_result(&ui, None, vec![peek_row(20)]);
    assert_eq!(source.sub_queue, MessageSubQueue::TransferDeadLetter);
    assert!(source.replay_destination().is_none());
    ui.idle();
    assert_eq!(
        ui.app.open_entities[&scoped].dead_letter.rows[0].sequence_number,
        9
    );
    assert_eq!(
        ui.app.open_entities[&scoped].transfer_dead_letter.rows[0].sequence_number,
        20
    );
    for name in [
        "Receive and delete…",
        "Retrieve by sequence",
        "Replay selected…",
    ] {
        assert!(
            ui.node(Role::Button, name).is_none(),
            "{name} must not appear"
        );
    }
}

#[test]
fn session_deferred_controls_send_the_current_lease() {
    let mut ui = Desktop::new();
    let scoped = scoped_queue(FIRST);
    let tab = ui.app.open_entities.get_mut(&scoped).unwrap();
    let Loadable::Loaded(EntityInfo::Queue(queue)) = &mut tab.info else {
        panic!("queue not loaded");
    };
    queue.properties.requires_session = true;
    let lease_id = Uuid::from_u128(10);
    let mut row = peek_row(104);
    row.state = MessageState::Deferred;
    tab.sessions.snapshot = Some(SessionSnapshot {
        lease_id,
        session_id: "fixture".into(),
        locked_until: time::OffsetDateTime::now_utc() + time::Duration::minutes(1),
        state: sift_backend::SessionState::Missing,
        messages: vec![row],
    });
    ui.idle();
    ui.button("Sessions");
    ui.button("Retrieve deferred message");
    let Command::ReceiveSession {
        req,
        ns,
        source,
        lease_id: actual,
        sequence_numbers,
        ..
    } = ui.one_command()
    else {
        panic!("expected a held-session receive");
    };
    assert_eq!(
        (ns, source, actual, sequence_numbers),
        (FIRST, message_source(false), lease_id, vec![104])
    );
    assert_eq!(
        ui.app.open_entities[&scoped].sessions.pending_request,
        Some(req)
    );
}
