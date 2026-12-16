use super::*;
use sift_backend::BackendError;

fn row(seq: i64) -> SiftMessage {
    let mut row = locked_message(seq, "sample", Uuid::nil());
    row.lock_token = None;
    row.locked_until = None;
    row
}

fn reply(ui: &mut Desktop, result: Result<Vec<SiftMessage>, BackendError>) -> RequestId {
    let Command::PeekMessages {
        req,
        ns,
        source,
        from_seq,
        ..
    } = ui.one_command()
    else {
        panic!("expected a peek")
    };
    ui.events
        .send(Event::Messages {
            completed_at: time::OffsetDateTime::UNIX_EPOCH,
            req,
            ns,
            source,
            from_seq,
            received: false,
            result,
        })
        .unwrap();
    ui.idle();
    ui.assert_no_commands();
    req
}

#[test]
fn failed_peek_keeps_snapshot_and_retries_only_the_captured_read() {
    let mut ui = Desktop::new();
    let key = scoped_queue(FIRST);
    ui.button("Messages");
    let source = message_source(false);
    ui.app.peek_messages(FIRST, source.clone(), None, 7, false);
    reply(&mut ui, Ok(vec![row(10), row(11)]));
    let view = &mut ui.app.tab_state(&key).main;
    let stamp = view.last_peek.unwrap();
    assert_eq!(stamp.0, time::OffsetDateTime::UNIX_EPOCH);
    assert!(!stamp.1.append && stamp.1.from_seq.is_none());
    view.selected = Some(1);
    view.row_selection.insert(11);
    ui.app
        .peek_messages(FIRST, source.clone(), Some(11), 7, false);
    reply(&mut ui, Err(BackendError::new("temporary failure")));
    assert_eq!(ui.app.open_entities[&key].main.last_peek, Some(stamp));
    assert!(ui.node(Role::Label, "Showing previous results").is_some());
    ui.app.tab_state(&key).main.fetch_count = 42;
    ui.button("Retry peek");
    let Command::PeekMessages {
        req,
        ns,
        source: retried,
        from_seq,
        count,
    } = ui.one_command()
    else {
        panic!("only peek is safe to retry")
    };
    assert_eq!(
        (ns, &retried, from_seq, count),
        (FIRST, &source, Some(11), 7)
    );
    ui.events
        .send(Event::Messages {
            completed_at: time::OffsetDateTime::UNIX_EPOCH,
            req,
            ns,
            source: retried,
            from_seq,
            received: false,
            result: Ok(vec![row(11)]),
        })
        .unwrap();
    ui.idle();
    let view = &ui.app.open_entities[&key].main;
    assert_eq!(view.selected, Some(0));
    assert!(view.row_selection.is_empty() && view.checked_locks.is_empty());
    assert!(!view.last_peek.unwrap().1.append);
    ui.app
        .peek_messages(FIRST, source.clone(), Some(12), 7, true);
    reply(&mut ui, Err(BackendError::new("request timed out")));
    ui.button("Retry peek");
    let view = &ui.app.open_entities[&key].main;
    let Some((_, MessageFetch::Peek(read))) = &view.pending_fetch else {
        panic!("expected append retry")
    };
    assert_eq!(
        (read.from_seq, read.count, read.append),
        (Some(12), 7, true)
    );
    reply(&mut ui, Ok(vec![]));
    let view = &ui.app.open_entities[&key].main;
    assert!(view.last_peek.unwrap().1.append);
    assert_eq!(view.rows.len(), 1);
    ui.app.peek_messages(FIRST, source.clone(), None, 7, false);
    reply(
        &mut ui,
        Err(BackendError::new("AmqpError(UnauthorizedAccess)")),
    );
    assert!(ui.node(Role::Button, "Retry peek").is_none());
    ui.app
        .run_action(AppAction::RetryPeek { ns: FIRST, source });
    ui.assert_no_commands();
}

#[test]
fn re_peek_retains_only_visible_inspection_and_reconnect_discards_pending_results() {
    let mut ui = Desktop::new();
    let key = scoped_queue(FIRST);
    let view = &mut ui.app.tab_state(&key).main;
    view.apply_peek(vec![row(1), row(2)], None, false);
    view.selected = Some(1);
    view.row_selection.insert(2);
    view.apply_peek(vec![row(2)], None, false);
    assert_eq!(view.selected, Some(0));
    assert!(view.row_selection.is_empty());
    view.table.query = "not-in-sample".into();
    view.apply_peek(vec![row(2)], None, false);
    assert!(view.selected.is_none());
    view.table.query.clear();
    view.replace_rows(vec![locked_message(2, "held", Uuid::from_u128(2))]);
    view.selected = Some(0);
    view.checked_locks.insert(Uuid::from_u128(2).to_string());
    view.apply_peek(vec![row(2)], None, false);
    assert!(
        view.selected.is_none() && view.checked_locks.is_empty() && view.row_selection.is_empty()
    );
    let source = message_source(true);
    ui.app.peek_messages(FIRST, source.clone(), None, 5, false);
    let Command::PeekMessages { req, .. } = ui.one_command() else {
        panic!()
    };
    let mut profile = NamespaceProfile::new_connection_string("East".into());
    profile.id = FIRST;
    ui.app.start_connect(profile, SecretString::default());
    assert!(matches!(ui.one_command(), Command::Connect { .. }));
    ui.events
        .send(Event::Messages {
            completed_at: time::OffsetDateTime::UNIX_EPOCH,
            req,
            ns: FIRST,
            source,
            from_seq: None,
            received: false,
            result: Ok(vec![row(4)]),
        })
        .unwrap();
    ui.idle();
    let tab = &ui.app.open_entities[&key];
    for view in [&tab.main, &tab.dead_letter, &tab.transfer_dead_letter] {
        assert!(!view.loading && view.pending_fetch.is_none());
        assert!(view.fetch_error.is_none() && view.last_peek.is_none() && view.rows.is_empty());
    }
    ui.assert_no_commands();
}

#[test]
fn reconnect_cannot_hide_an_uncertain_destructive_receive() {
    let mut ui = Desktop::new();
    ui.button("Messages");
    let mut profile = NamespaceProfile::new_connection_string("Different".into());
    profile.id = FIRST;
    profile.endpoint = Some("sb://other.example/".parse().unwrap());
    ui.app.receive_messages(
        FIRST,
        message_source(false),
        ReceiveMode::ReceiveAndDelete,
        1,
    );
    let Command::ReceiveMessages {
        req, ns, source, ..
    } = ui.one_command()
    else {
        panic!("expected receive")
    };
    ui.app
        .start_connect(profile.clone(), SecretString::default());
    ui.assert_no_commands();
    ui.events
        .send(Event::Messages {
            req,
            ns,
            source,
            from_seq: None,
            received: true,
            completed_at: time::OffsetDateTime::UNIX_EPOCH,
            result: Err(BackendError::new("timeout")),
        })
        .unwrap();
    ui.idle();
    assert!(
        ui.node(
            Role::Label,
            "Some messages may already have been removed. Check the queue before receiving again."
        )
        .is_some()
    );
    ui.app
        .start_connect(profile.clone(), SecretString::default());
    ui.assert_no_commands();
    assert_eq!(ui.app.connection(ns).unwrap().name, "East");
    ui.button("Acknowledge warning");
    ui.app.start_connect(profile, SecretString::default());
    assert!(matches!(ui.one_command(), Command::Connect { .. }));
}

#[test]
fn detached_and_docked_queues_show_distinct_live_breadcrumbs() {
    let mut ui = Desktop::new();
    ui.app.connections[0].environment = Some(ProfileEnvironment::Dev);
    ui.button("Messages");
    let east = "Dev · Main · East › orders-east › orders";
    assert!(ui.node(Role::Label, east).is_some());
    ui.app
        .run_action(AppAction::PopOutEntity(scoped_queue(FIRST)));
    ui.app.open_entity_tab(&scoped_queue(SECOND));
    ui.app.tab_state(&scoped_queue(SECOND)).page = EntityPage::DeadLetter;
    ui.idle();
    assert!(ui.node(Role::Label, east).is_some());
    assert!(
        ui.node(
            Role::Label,
            "Unset · Dead-letter queue · West › orders-west › orders"
        )
        .is_some()
    );
    ui.assert_no_commands();
}
