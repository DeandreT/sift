use super::*;
use sift_backend::{MessageSubQueue, SessionSnapshot};

#[test]
fn archive_dialog_saves_selected_rows_without_refreshing_the_grid_or_acting_on_locks() {
    let mut ui = Desktop::new();
    ui.button("Messages");
    let scoped = scoped_queue(FIRST);
    let view = &mut ui.app.tab_state(&scoped).main;
    view.replace_rows(vec![peek_row(11), peek_row(12)]);
    view.row_selection.insert(12);
    ui.idle();
    ui.button("Archive messages…");
    ui.click(Role::RadioButton, "Selected (1)");
    let temp = tempfile::tempdir().expect("private output");
    let folder = temp.path().join("archive");
    let dialog = ui.app.archive.as_mut().expect("dialog");
    dialog.folder = Some(folder.clone());
    ui.idle();
    ui.button("Start archive");
    let start = std::time::Instant::now();
    while ui.node(Role::Button, "Close archive").is_none() {
        assert!(start.elapsed() < std::time::Duration::from_secs(15));
        ui.idle();
        std::thread::yield_now();
    }
    let checkpoint = std::fs::read(folder.join("checkpoint-00000001.json")).expect("saved");
    let page: serde_json::Value = serde_json::from_slice(&checkpoint).expect("checkpoint");
    assert_eq!(page["sequences"], serde_json::json!([12]));
    let header = std::fs::read(folder.join("source.json")).expect("source");
    let header: serde_json::Value = serde_json::from_slice(&header).expect("header");
    assert_eq!(
        header["source"]["namespace_host"],
        "sample.servicebus.windows.net"
    );
    let view = &ui.app.open_entities[&scoped].main;
    assert_eq!(view.rows.len(), 2);
    assert!(view.row_selection.contains(&12));
    ui.button("Close archive");
    ui.assert_no_commands();
}

#[test]
fn archive_continue_after_limit_or_cancel_keeps_folder_and_requires_confirmation() {
    for cancel in [false, true] {
        let mut ui = Desktop::new();
        ui.button("Messages");
        let view = &mut ui.app.tab_state(&scoped_queue(FIRST)).main;
        view.replace_rows(vec![peek_row(11), peek_row(12)]);
        ui.idle();
        ui.button("Archive messages…");
        let temp = tempfile::tempdir().expect("private output");
        let root = temp.path().join("archive");
        let mut dialog = ui.app.archive.take().expect("dialog");
        dialog.folder = Some(root.clone());
        dialog.start_partial(&mut ui.app, cancel);
        ui.app.archive = Some(dialog);
        let start = std::time::Instant::now();
        let wait = |ui: &mut Desktop| {
            ui.idle();
            while ui.node(Role::Button, "Continue archive").is_none() {
                assert!(start.elapsed() < std::time::Duration::from_secs(15));
                ui.idle();
                std::thread::yield_now();
            }
        };
        wait(&mut ui);
        ui.button("Continue archive");
        let file = if cancel {
            "checkpoint-00000001.json"
        } else {
            "checkpoint-00000002.json"
        };
        assert!(!root.join(file).exists());
        ui.button("Resume archive");
        wait(&mut ui);
        let bytes = std::fs::read(root.join(file)).expect("continued");
        let page: serde_json::Value = serde_json::from_slice(&bytes).expect("page");
        assert_eq!(page["sequences"][0], if cancel { 11 } else { 12 });
        ui.button("Start new archive");
        assert!(ui.app.archive.as_ref().expect("dialog").folder.is_none());
        ui.assert_no_commands();
    }
}

#[test]
fn dlq_archive_requires_an_explicit_start_and_preserves_peek_history() {
    let mut ui = Desktop::new();
    ui.button("Dead-letter (0)");
    ui.button("Archive messages…");
    ui.click(Role::RadioButton, "Peek multiple pages");
    ui.type_confirmation("Front or sequence", "123");
    ui.button("Close archive");
    ui.assert_no_commands();
    let view = &ui.app.open_entities[&scoped_queue(FIRST)].dead_letter;
    assert!(!view.has_peeked());
}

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
            completed_at: time::OffsetDateTime::UNIX_EPOCH,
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
            completed_at: time::OffsetDateTime::UNIX_EPOCH,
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
            completed_at: time::OffsetDateTime::UNIX_EPOCH,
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
        "Replay checked…",
    ] {
        assert!(
            ui.node(Role::Button, name).is_none(),
            "{name} must not appear"
        );
    }
}

#[test]
fn scoped_session_lookup_uses_the_verified_link_without_management_metadata() {
    let mut ui = Desktop::new();
    let scoped = scoped_queue(FIRST);
    let connection = ui.app.connection_mut(FIRST).unwrap();
    connection.scope = Some(scoped.path.clone());
    connection.scoped_session_required = true;
    let mut profile = NamespaceProfile::new_connection_string("East".into());
    profile.id = FIRST;
    let endpoint = "sb://orders-east.servicebus.windows.net/";
    profile.endpoint = Some(endpoint.parse().unwrap());
    ui.app.config.upsert_profile(profile);
    ui.app
        .open_entities
        .get_mut(&scoped)
        .unwrap()
        .sessions
        .bind_state_endpoint(Some(endpoint));
    ui.app.open_entities.get_mut(&scoped).unwrap().info = Loadable::NotLoaded;
    ui.idle();
    ui.button("Messages");
    ui.button("By sequence…");
    ui.type_confirmation("Sequence number", "9007199254740993");
    ui.button("Open in Sessions");
    let tab = &ui.app.open_entities[&scoped];
    assert_eq!(tab.page, EntityPage::Sessions);
    assert_eq!(tab.sessions.deferred_sequence_input, "9007199254740993");
    assert!(ui.node(Role::Button, "Preview CLI inspection").is_none());
    ui.assert_no_commands();
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "one real-control workflow from queue lookup through release, copy, and reacceptance"
)]
fn session_lookup_preserves_the_full_sequence_and_cannot_settle_after_release() {
    const SEQUENCE: i64 = 9_007_199_254_740_993;
    const SESSION: &str = "fixture ";
    let mut ui = Desktop::new();
    let mut profile = NamespaceProfile::new_connection_string("East".into());
    profile.id = FIRST;
    let endpoint = "sb://orders-east.servicebus.windows.net/";
    profile.endpoint = Some(endpoint.parse().unwrap());
    ui.app.config.profiles.push(profile);
    let scoped = scoped_queue(FIRST);
    let tab = ui.app.open_entities.get_mut(&scoped).unwrap();
    tab.sessions.bind_state_endpoint(Some(endpoint));
    let Loadable::Loaded(EntityInfo::Queue(queue)) = &mut tab.info else {
        panic!("queue not loaded");
    };
    queue.properties.requires_session = true;
    ui.idle();
    ui.button("Messages");
    ui.button("By sequence…");
    ui.type_confirmation("Sequence number", &SEQUENCE.to_string());
    ui.button("Open in Sessions");
    ui.assert_no_commands();
    assert!(
        ui.node(Role::Button, "Retrieve by sequence")
            .expect("lookup requires a lease")
            .is_disabled()
    );
    ui.type_confirmation("named session", SESSION);
    ui.button("Accept this session");
    let Command::BrowseSession {
        req,
        ns,
        source,
        session_id,
        ..
    } = ui.one_command()
    else {
        panic!("expected an explicit session accept");
    };
    assert_eq!(
        (ns, &source, session_id.as_deref()),
        (FIRST, &message_source(false), Some(SESSION))
    );

    let lease_id = Uuid::from_u128(10);
    let mut row = peek_row(SEQUENCE);
    row.state = MessageState::Deferred;
    let snapshot = SessionSnapshot {
        lease_id,
        session_id: SESSION.into(),
        locked_until: time::OffsetDateTime::now_utc() + time::Duration::minutes(1),
        state: sift_backend::SessionState::Missing,
        messages: vec![row.clone()],
    };
    ui.events
        .send(Event::Session {
            req,
            ns,
            source,
            result: Ok(snapshot.clone()),
        })
        .unwrap();
    ui.idle();
    ui.button(&format!("#{SEQUENCE}"));
    assert!(ui.node(Role::Button, "Complete").is_none());
    ui.type_confirmation("Sequence number", "17");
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
        (ns, &source, actual, sequence_numbers),
        (FIRST, &message_source(false), lease_id, vec![SEQUENCE])
    );
    row.lock_token = Some("fixture-held-delivery".into());
    row.locked_until = Some(snapshot.locked_until);
    ui.events
        .send(Event::Session {
            req,
            ns,
            source,
            result: Ok(SessionSnapshot {
                messages: vec![row],
                ..snapshot
            }),
        })
        .unwrap();
    ui.idle();
    assert_eq!(
        ui.app.open_entities[&scoped].sessions.selected_sequence,
        Some(SEQUENCE)
    );
    assert!(ui.node(Role::Button, "Complete").is_some());
    ui.button("Release session");
    assert!(
        matches!(ui.one_command(), Command::ReleaseSession { ns: FIRST, source, lease_id: id }
        if source == message_source(false) && id == lease_id)
    );
    assert!(
        ui.node(Role::Label, &format!("Last sequence: {SEQUENCE}"))
            .is_some()
    );
    assert!(ui.node(Role::Button, "Complete").is_none());
    ui.type_confirmation("named session", "other");
    ui.button("Use recovery details");
    ui.button("Preview CLI inspection");
    let expected = format!(
        "sift-cli message peek --profile {FIRST} --queue={QUEUE} --source main --from-sequence {SEQUENCE} --limit 5 --output jsonl"
    );
    assert!(ui.node(Role::Label, &expected).is_some());
    ui.button("Copy command");
    ui.app.config.profile_mut(FIRST).unwrap().endpoint =
        Some("sb://other.servicebus.windows.net/".parse().unwrap());
    ui.idle();
    assert!(ui.node(Role::Button, "Preview CLI inspection").is_none());
    assert!(ui.node(Role::Button, "Copy command").is_none());
    ui.assert_no_commands();
    ui.button("Accept this session");
    assert!(matches!(
        ui.one_command(),
        Command::BrowseSession { ns: FIRST, source, session_id: Some(id), .. }
            if source == message_source(false) && id == SESSION
    ));
}
