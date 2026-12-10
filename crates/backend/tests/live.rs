//! End-to-end messaging through the real backend command/event channels.
//!
//! Azure tests self-skip unless `SIFT_TEST_SB_CONNECTION_STRING` is set and
//! `SIFT_TEST_SB_MUTATE=1`. Only touches a uniquely-named `sift-test-*`
//! queue, which is created and deleted by the test itself.
//! The ignored Floci smoke uses the separate fixture in `scripts/test-floci.sh`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use sift_backend::{
    Command, Disposition, EntityPath, Event, HeldDelivery, LockAction, LockOutcome, MessageSource,
    MessageSubQueue, OpSummary, ReceiveMode,
};
use sift_core::config::NamespaceProfile;
use sift_core::connection::NamespaceConnection;
use sift_core::message::{OutboundMessage, PropertyValue, SiftMessage};
use sift_core::secrets::SecretString;
use sift_mgmt::{ManagementClient, QueueProperties};

#[path = "support/floci_batch_files.rs"]
mod floci_batch_files;
#[path = "support/floci_resubmit.rs"]
mod floci_resubmit;
#[path = "support/floci_routed_replay.rs"]
mod floci_routed_replay;

const WAIT: Duration = Duration::from_secs(30);

fn held(row: &SiftMessage) -> HeldDelivery {
    HeldDelivery {
        sequence_number: row.sequence_number,
        lock_token: row.lock_token.clone().expect("lock token"),
    }
}

fn expect_lock_submissions(events: &crossbeam_channel::Receiver<Event>, count: usize) {
    recv_until(events, |event| match event {
        Event::LocksFinished { report, .. } => {
            assert_eq!(report.entries.len(), count);
            for entry in report.entries {
                assert!(
                    matches!(entry.outcome, LockOutcome::Submitted | LockOutcome::Settled),
                    "{entry:?}"
                );
            }
            Some(())
        }
        _ => None,
    });
}

fn recv_until<T>(
    rx: &crossbeam_channel::Receiver<Event>,
    mut pick: impl FnMut(Event) -> Option<T>,
) -> T {
    let deadline = Instant::now() + WAIT;
    loop {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .expect("timed out waiting for a backend event");
        let event = rx
            .recv_timeout(remaining)
            .expect("backend event channel closed or timed out");
        if let Some(value) = pick(event) {
            return value;
        }
    }
}

#[test]
fn live_messaging_round_trip() {
    let Ok(connection_string) = std::env::var("SIFT_TEST_SB_CONNECTION_STRING") else {
        eprintln!("skipped: SIFT_TEST_SB_CONNECTION_STRING not set");
        return;
    };
    if std::env::var("SIFT_TEST_SB_MUTATE").as_deref() != Ok("1") {
        eprintln!("skipped: SIFT_TEST_SB_MUTATE != 1");
        return;
    }
    messaging_round_trip(&connection_string);
}

#[test]
#[ignore = "requires the disposable Floci AZ broker; run scripts/test-floci.sh"]
fn floci_messaging_round_trip() {
    let connection_string =
        std::env::var("SIFT_TEST_FLOCI_CONNECTION_STRING").expect("run scripts/test-floci.sh");
    let conn =
        NamespaceConnection::parse(&connection_string).expect("valid Floci connection string");
    assert!(
        conn.use_development_emulator,
        "only run against a local emulator"
    );
    messaging_round_trip(&connection_string);
    scheduled_deferred_export(&connection_string);
    disconnect_stops_purge(&connection_string);
    purge_and_resubmit(&connection_string);
    floci_resubmit::selective_replay_preserves_wire_and_unselected_locks(&connection_string);
    floci_routed_replay::run(&connection_string, None);
    floci_batch_files::import_export_round_trip(&connection_string);
}

#[test]
#[ignore = "requires two independent disposable Floci AZ brokers"]
fn floci_routed_replay_two_brokers() {
    let primary = std::env::var("SIFT_TEST_FLOCI_CONNECTION_STRING").expect("primary broker");
    let secondary =
        std::env::var("SIFT_TEST_FLOCI_SECOND_CONNECTION_STRING").expect("secondary broker");
    floci_routed_replay::run(&primary, Some(&secondary));
}

#[test]
#[ignore = "requires a disposable Floci AZ broker"]
fn floci_imported_batch_round_trip() {
    let connection_string =
        std::env::var("SIFT_TEST_FLOCI_CONNECTION_STRING").expect("run with scripts/with-floci.sh");
    floci_batch_files::import_export_round_trip(&connection_string);
}

#[allow(clippy::too_many_lines)] // ordered end-to-end scenario
fn disconnect_stops_purge(connection_string: &str) {
    let conn = NamespaceConnection::parse(connection_string).expect("valid Floci connection");
    let mgmt = ManagementClient::new(&conn).expect("management client");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("management runtime");
    let name = format!("sift-test-disconnect-{}", uuid::Uuid::new_v4());
    rt.block_on(mgmt.create_queue(&QueueProperties {
        name: name.clone(),
        ..QueueProperties::default()
    }))
    .expect("create scratch queue");
    let (backend, events) = sift_backend::spawn(Arc::new(|| {}));
    let profile = NamespaceProfile::new_connection_string("purge-disconnect".into());
    let ns = profile.id;
    let sender_profile = NamespaceProfile::new_connection_string("independent-producer".into());
    let sender_ns = sender_profile.id;
    for profile in [profile, sender_profile] {
        let req = backend.next_request();
        backend.send(Command::Connect {
            req,
            profile,
            secret: SecretString::from(connection_string),
        });
        recv_until(&events, |e| match e {
            Event::Connected {
                req: actual,
                result,
                ..
            } if actual == req => Some(result.expect("connect")),
            _ => None,
        });
    }
    let target = EntityPath::Queue(name.clone());
    let send = |body: &str| {
        backend.send(Command::SendMessages {
            req: backend.next_request(),
            ns: sender_ns,
            target: target.clone(),
            messages: vec![OutboundMessage {
                body: body.to_owned(),
                ..OutboundMessage::default()
            }],
        });
    };
    send("purge this");
    recv_until(&events, |e| match e {
        Event::Sent { result, .. } => Some(result.expect("seed purge")),
        _ => None,
    });
    let op = backend.next_op();
    let source = MessageSource::main(target.clone());
    backend.send(Command::StartPurge {
        op,
        ns,
        source: source.clone(),
    });
    recv_until(&events, |e| match e {
        Event::OpProgress {
            op: actual,
            done: 1,
            ..
        } if actual == op => Some(()),
        _ => None,
    });
    backend.send(Command::Disconnect { ns });
    // Another producer can publish while a disconnected purge waits for a batch.
    send("keep this");
    let mut producer_acknowledged = false;
    let mut finished = None;
    let (cancelled, summary) = recv_until(&events, |e| {
        match e {
            Event::OpFinished {
                op: actual,
                cancelled,
                result,
                ..
            } if actual == op => {
                finished = Some((cancelled, result.expect("purge completion")));
            }
            Event::Sent { result, .. } => {
                result.expect("send after disconnect");
                producer_acknowledged = true;
            }
            _ => {}
        }
        if producer_acknowledged {
            finished.take()
        } else {
            None
        }
    });
    assert!(cancelled, "purge continued after disconnect: {summary:?}");
    assert_eq!(summary.processed, 1);
    backend.send(Command::PeekMessages {
        req: backend.next_request(),
        ns: sender_ns,
        source,
        from_seq: None,
        count: 10,
    });
    let remaining = recv_until(&events, |e| match e {
        Event::Messages { result, .. } => Some(result.expect("peek remaining message")),
        _ => None,
    });
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].body.text.as_deref(), Some("keep this"));
    backend.send(Command::Shutdown);
    rt.block_on(mgmt.delete_queue(&name))
        .expect("delete scratch queue");
}

#[allow(clippy::too_many_lines)] // a linear end-to-end scenario reads best in one function
fn messaging_round_trip(connection_string: &str) {
    // A scratch queue, created directly via the management client.
    let conn = NamespaceConnection::parse(connection_string).expect("valid connection string");
    let mgmt = ManagementClient::new(&conn).expect("management client");
    let queue_name = format!("sift-test-msg-{}", uuid::Uuid::new_v4());
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime for mgmt calls");
    rt.block_on(mgmt.create_queue(&QueueProperties {
        name: queue_name.clone(),
        ..QueueProperties::default()
    }))
    .expect("create scratch queue");

    // Drive the real backend.
    let (backend, events) = sift_backend::spawn(Arc::new(|| {}));
    let profile = NamespaceProfile::new_connection_string("live-test".into());
    let ns = profile.id;
    backend.send(Command::Connect {
        req: backend.next_request(),
        profile,
        secret: SecretString::from(connection_string),
    });
    recv_until(&events, |e| match e {
        Event::Connected { result, .. } => Some(result.expect("connect")),
        _ => None,
    });

    let queue_path = EntityPath::Queue(queue_name.clone());
    let source = MessageSource::main(queue_path.clone());
    let dlq_source = MessageSource::dead_letter(queue_path.clone());

    let mut properties = vec![
        ("origin".to_owned(), "sift-live-test".into()),
        ("enabled".to_owned(), PropertyValue::Bool(true)),
        ("priority".to_owned(), PropertyValue::Int(3)),
        ("enabledText".to_owned(), "true".into()),
        ("priorityText".to_owned(), "3".into()),
    ];
    // Azure Service Bus can reject AMQP binary application properties even
    // when small. The disposable broker exercises binary separately.
    if conn.use_development_emulator {
        properties.push((
            "opaqueBytes".to_owned(),
            PropertyValue::Binary(vec![0, 128, 255]),
        ));
    }
    let assert_properties = |received: &[(String, PropertyValue)]| {
        assert_eq!(received.len(), properties.len());
        for property in &properties {
            assert!(
                received.contains(property),
                "missing or changed property: {property:?}"
            );
        }
    };
    // Send three messages with different shapes.
    backend.send(Command::SendMessages {
        req: backend.next_request(),
        ns,
        target: queue_path.clone(),
        messages: vec![
            OutboundMessage {
                body: r#"{"kind":"json","n":1}"#.into(),
                content_type: Some("application/json".into()),
                subject: Some("first".into()),
                application_properties: properties.clone(),
                reply_to_session_id: Some("reply-session".into()),
                ..OutboundMessage::default()
            },
            OutboundMessage {
                body: "plain text body".into(),
                subject: Some("second".into()),
                ..OutboundMessage::default()
            },
            OutboundMessage {
                body: "third".into(),
                ..OutboundMessage::default()
            },
        ],
    });
    recv_until(&events, |e| match e {
        Event::Sent { result, count, .. } => {
            result.expect("send");
            assert_eq!(count, 3);
            Some(())
        }
        _ => None,
    });

    // Peek: all three visible, JSON body decoded and pretty-printed.
    backend.send(Command::PeekMessages {
        req: backend.next_request(),
        ns,
        source: source.clone(),
        from_seq: None,
        count: 10,
    });
    let peeked = recv_until(&events, |e| match e {
        Event::Messages {
            received: false,
            result,
            ..
        } => Some(result.expect("peek")),
        _ => None,
    });
    assert_eq!(peeked.len(), 3);
    let json_msg = peeked
        .iter()
        .find(|m| m.subject.as_deref() == Some("first"))
        .expect("json message present");
    assert_eq!(json_msg.body.format, sift_core::body::BodyFormat::Json);
    assert!(
        json_msg
            .body
            .text
            .as_deref()
            .expect("decoded JSON text")
            .contains("\"n\": 1")
    );
    assert_properties(&json_msg.application_properties);
    assert_eq!(
        json_msg.reply_to_session_id.as_deref(),
        Some("reply-session")
    );
    for expected in &peeked[1..] {
        let req = backend.next_request();
        backend.send(Command::PeekMessages {
            req,
            ns,
            source: source.clone(),
            from_seq: Some(expected.sequence_number),
            count: 1,
        });
        let page = recv_until(&events, |event| match event {
            Event::Messages {
                req: reply, result, ..
            } if reply == req => Some(result.expect("peek at known sequence")),
            _ => None,
        });
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].sequence_number, expected.sequence_number);
    }

    // Receive one with a lock and dead-letter it.
    backend.send(Command::ReceiveMessages {
        req: backend.next_request(),
        ns,
        source: source.clone(),
        mode: ReceiveMode::PeekLock,
        count: 1,
    });
    let locked = recv_until(&events, |e| match e {
        Event::Messages {
            received: true,
            result,
            ..
        } => Some(result.expect("receive")),
        _ => None,
    });
    assert_properties(&locked[0].application_properties);
    let delivery = held(&locked[0]);
    if conn.use_development_emulator {
        let before = locked[0].locked_until.expect("Floci supplies a deadline");
        // Floci timestamps are in milliseconds; ensure the requests use different ticks.
        std::thread::sleep(Duration::from_millis(10));
        backend.send(Command::ActOnLocks {
            req: backend.next_request(),
            ns,
            source: source.clone(),
            selected: vec![delivery.clone()],
            action: LockAction::Renew,
        });
        recv_until(&events, |event| match event {
            Event::LocksFinished { report, .. } => {
                let [entry] = report.entries.as_slice() else {
                    panic!("expected one renewal result");
                };
                assert_eq!(entry.delivery, delivery);
                assert!(
                    matches!(entry.outcome, LockOutcome::Renewed(until) if until > before),
                    "{entry:?}"
                );
                Some(())
            }
            _ => None,
        });
    }
    backend.send(Command::ActOnLocks {
        req: backend.next_request(),
        ns,
        source: source.clone(),
        selected: vec![delivery],
        action: LockAction::Settle(Disposition::DeadLetter {
            reason: Some("sift-live-test".into()),
            description: Some("Custom broker smoke description".into()),
        }),
    });
    expect_lock_submissions(&events, 1);

    // The DLQ now holds it, with the reason we set.
    backend.send(Command::PeekMessages {
        req: backend.next_request(),
        ns,
        source: dlq_source.clone(),
        from_seq: None,
        count: 10,
    });
    let dlq = recv_until(&events, |e| match e {
        Event::Messages {
            received: false,
            result,
            ..
        } => Some(result.expect("peek DLQ")),
        _ => None,
    });
    assert_eq!(dlq.len(), 1);
    assert_eq!(dlq[0].dead_letter_reason.as_deref(), Some("sift-live-test"));
    assert_eq!(
        dlq[0].dead_letter_error_description.as_deref(),
        Some("Custom broker smoke description"),
    );

    // Receive it from the DLQ and complete (permanently remove) it.
    backend.send(Command::ReceiveMessages {
        req: backend.next_request(),
        ns,
        source: dlq_source.clone(),
        mode: ReceiveMode::PeekLock,
        count: 1,
    });
    let dlq_locked = recv_until(&events, |e| match e {
        Event::Messages {
            received: true,
            result,
            ..
        } => Some(result.expect("receive DLQ")),
        _ => None,
    });
    backend.send(Command::ActOnLocks {
        req: backend.next_request(),
        ns,
        source: dlq_source.clone(),
        selected: vec![held(&dlq_locked[0])],
        action: LockAction::Settle(Disposition::Complete),
    });
    expect_lock_submissions(&events, 1);
    if conn.use_development_emulator {
        backend.send(Command::PeekMessages {
            req: backend.next_request(),
            ns,
            source: dlq_source,
            // Start at the original delivery so the previous peek's cursor cannot skip it.
            from_seq: Some(dlq[0].sequence_number),
            count: 10,
        });
        let dlq = recv_until(&events, |e| match e {
            Event::Messages {
                received: false,
                result,
                ..
            } => Some(result.expect("peek DLQ after completion")),
            _ => None,
        });
        assert!(dlq.is_empty(), "completed message must leave the DLQ");
    }

    // The main queue now holds the two messages we neither locked nor
    // dead-lettered. Peek sees through locks, so this is a stable assertion.
    backend.send(Command::PeekMessages {
        req: backend.next_request(),
        ns,
        source: source.clone(),
        from_seq: None,
        count: 10,
    });
    let remaining = recv_until(&events, |e| match e {
        Event::Messages {
            received: false,
            result,
            ..
        } => Some(result.expect("peek remaining")),
        _ => None,
    });
    assert_eq!(remaining.len(), 2);
    assert!(
        remaining.iter().all(|m| m.dead_letter_reason.is_none()),
        "dead-lettered message must not remain on the main queue"
    );

    if conn.use_development_emulator {
        let req = backend.next_request();
        let transfer = MessageSource {
            entity: queue_path,
            sub_queue: MessageSubQueue::TransferDeadLetter,
        };
        backend.send(Command::PeekMessages {
            req,
            ns,
            source: transfer.clone(),
            from_seq: None,
            count: 10,
        });
        let result = recv_until(&events, |event| match event {
            Event::Messages {
                req: actual,
                source,
                result,
                ..
            } if actual == req => {
                assert_eq!(source, transfer);
                Some(result)
            }
            _ => None,
        });
        match result {
            Ok(rows) => assert!(
                rows.is_empty(),
                "transfer DLQ must not show main queue messages"
            ),
            Err(error) => eprintln!("Floci transfer DLQ peek was rejected: {error}"),
        }
    }

    backend.send(Command::Disconnect { ns });
    rt.block_on(mgmt.delete_queue(&queue_name))
        .expect("delete scratch queue");
    if conn.use_development_emulator {
        assert!(matches!(
            rt.block_on(mgmt.get_queue(&queue_name)),
            Err(sift_mgmt::MgmtError::NotFound { .. })
        ));
    }
    eprintln!("messaging round trip OK on '{queue_name}'");
}

#[test]
fn live_purge_and_resubmit() {
    let Ok(connection_string) = std::env::var("SIFT_TEST_SB_CONNECTION_STRING") else {
        eprintln!("skipped: SIFT_TEST_SB_CONNECTION_STRING not set");
        return;
    };
    if std::env::var("SIFT_TEST_SB_MUTATE").as_deref() != Ok("1") {
        eprintln!("skipped: SIFT_TEST_SB_MUTATE != 1");
        return;
    }
    purge_and_resubmit(&connection_string);
}

#[allow(clippy::too_many_lines)] // a linear end-to-end scenario reads best in one function
fn purge_and_resubmit(connection_string: &str) {
    let conn = NamespaceConnection::parse(connection_string).expect("valid connection string");
    let mgmt = ManagementClient::new(&conn).expect("management client");
    let queue_name = format!("sift-test-op-{}", uuid::Uuid::new_v4());
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime for mgmt calls");
    rt.block_on(mgmt.create_queue(&QueueProperties {
        name: queue_name.clone(),
        ..QueueProperties::default()
    }))
    .expect("create scratch queue");

    let (backend, events) = sift_backend::spawn(Arc::new(|| {}));
    let profile = NamespaceProfile::new_connection_string("live-op-test".into());
    let ns = profile.id;
    backend.send(Command::Connect {
        req: backend.next_request(),
        profile,
        secret: SecretString::from(connection_string),
    });
    recv_until(&events, |e| match e {
        Event::Connected { result, .. } => Some(result.expect("connect")),
        _ => None,
    });

    let queue_path = EntityPath::Queue(queue_name.clone());
    let main = MessageSource::main(queue_path.clone());
    let dlq = MessageSource::dead_letter(queue_path.clone());
    let send_n = |n: usize| {
        backend.send(Command::SendMessages {
            req: backend.next_request(),
            ns,
            target: queue_path.clone(),
            messages: (0..n)
                .map(|i| OutboundMessage {
                    body: format!("msg {i}"),
                    ..OutboundMessage::default()
                })
                .collect(),
        });
        recv_until(&events, |e| match e {
            Event::Sent { result, .. } => {
                result.expect("send");
                Some(())
            }
            _ => None,
        });
    };
    let op_summary = |events: &crossbeam_channel::Receiver<Event>| -> Result<OpSummary, String> {
        recv_until(events, |e| match e {
            Event::OpFinished {
                result, cancelled, ..
            } => {
                assert!(
                    !cancelled,
                    "an ordinary drain should finish without cancellation"
                );
                Some(result.map_err(|e| e.message))
            }
            _ => None,
        })
    };

    // Purge: send 5, drain them all.
    send_n(5);
    backend.send(Command::StartPurge {
        op: backend.next_op(),
        ns,
        source: main.clone(),
    });
    let purged = op_summary(&events).expect("purge");
    assert_eq!(purged.processed, 5);

    // Resubmit: send 3, dead-letter each, then move them back to the queue.
    send_n(3);
    let mut dead_lettered = 0;
    while dead_lettered < 3 {
        backend.send(Command::ReceiveMessages {
            req: backend.next_request(),
            ns,
            source: main.clone(),
            mode: ReceiveMode::PeekLock,
            count: 3,
        });
        let batch = recv_until(&events, |e| match e {
            Event::Messages {
                received: true,
                result,
                ..
            } => Some(result.expect("receive")),
            _ => None,
        });
        backend.send(Command::ActOnLocks {
            req: backend.next_request(),
            ns,
            source: main.clone(),
            selected: batch.iter().map(held).collect(),
            action: LockAction::Settle(Disposition::DeadLetter {
                reason: Some("sift-op-test".into()),
                description: Some("Seed for bulk resubmit".into()),
            }),
        });
        expect_lock_submissions(&events, batch.len());
        dead_lettered += batch.len();
    }

    backend.send(Command::StartResubmit {
        op: backend.next_op(),
        ns,
        source: dlq,
        target: queue_path.clone(),
    });
    let resubmitted = op_summary(&events).expect("resubmit");
    assert_eq!(resubmitted.processed, 3);

    // The 3 resubmitted messages are back on the main queue (fresh, no DLQ mark).
    backend.send(Command::PeekMessages {
        req: backend.next_request(),
        ns,
        source: main,
        from_seq: None,
        count: 10,
    });
    let back = recv_until(&events, |e| match e {
        Event::Messages {
            received: false,
            result,
            ..
        } => Some(result.expect("peek after resubmit")),
        _ => None,
    });
    assert_eq!(back.len(), 3);
    assert!(back.iter().all(|m| m.dead_letter_reason.is_none()));

    backend.send(Command::Disconnect { ns });
    rt.block_on(mgmt.delete_queue(&queue_name))
        .expect("delete scratch queue");
    eprintln!("purge + resubmit OK on '{queue_name}'");
}

#[test]
fn live_scheduled_deferred_export() {
    let Ok(connection_string) = std::env::var("SIFT_TEST_SB_CONNECTION_STRING") else {
        eprintln!("skipped: SIFT_TEST_SB_CONNECTION_STRING not set");
        return;
    };
    if std::env::var("SIFT_TEST_SB_MUTATE").as_deref() != Ok("1") {
        eprintln!("skipped: SIFT_TEST_SB_MUTATE != 1");
        return;
    }
    scheduled_deferred_export(&connection_string);
}

#[allow(clippy::too_many_lines)] // a linear end-to-end scenario reads best in one function
fn scheduled_deferred_export(connection_string: &str) {
    let conn = NamespaceConnection::parse(connection_string).expect("valid connection string");
    let mgmt = ManagementClient::new(&conn).expect("management client");
    let queue_name = format!("sift-test-sd-{}", uuid::Uuid::new_v4());
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime for mgmt calls");
    rt.block_on(mgmt.create_queue(&QueueProperties {
        name: queue_name.clone(),
        ..QueueProperties::default()
    }))
    .expect("create scratch queue");

    let (backend, events) = sift_backend::spawn(Arc::new(|| {}));
    let profile = NamespaceProfile::new_connection_string("live-sd-test".into());
    let ns = profile.id;
    backend.send(Command::Connect {
        req: backend.next_request(),
        profile,
        secret: SecretString::from(connection_string),
    });
    recv_until(&events, |e| match e {
        Event::Connected { result, .. } => Some(result.expect("connect")),
        _ => None,
    });

    let queue_path = EntityPath::Queue(queue_name.clone());
    let source = MessageSource::main(queue_path.clone());

    // Floci implements deferral, but not the schedule/cancel operations.
    if !conn.use_development_emulator {
        // Schedule a message an hour out; it should come back as a sequence number.
        backend.send(Command::ScheduleMessages {
            req: backend.next_request(),
            ns,
            target: queue_path.clone(),
            messages: vec![OutboundMessage {
                body: "scheduled".into(),
                ..OutboundMessage::default()
            }],
            enqueue_at: time::OffsetDateTime::now_utc() + time::Duration::hours(1),
        });
        let seqs = recv_until(&events, |e| match e {
            Event::Sent { result, .. } => Some(result.expect("schedule")),
            _ => None,
        });
        assert_eq!(seqs.len(), 1);

        // Peek sees it in the scheduled state.
        backend.send(Command::PeekMessages {
            req: backend.next_request(),
            ns,
            source: source.clone(),
            from_seq: None,
            count: 10,
        });
        let scheduled = recv_until(&events, |e| match e {
            Event::Messages {
                received: false,
                result,
                ..
            } => Some(result.expect("peek scheduled")),
            _ => None,
        });
        assert!(
            scheduled
                .iter()
                .any(|m| m.state == sift_core::message::MessageState::Scheduled)
        );

        // Cancel it by sequence number.
        backend.send(Command::CancelScheduled {
            req: backend.next_request(),
            ns,
            target: queue_path.clone(),
            sequence_number: seqs[0],
        });
        recv_until(&events, |e| match e {
            Event::ScheduledCancelled { result, .. } => {
                let _: () = result.expect("cancel scheduled");
                Some(())
            }
            _ => None,
        });
    }

    // Defer round-trip: send, lock, defer, retrieve by sequence number.
    backend.send(Command::SendMessages {
        req: backend.next_request(),
        ns,
        target: queue_path.clone(),
        messages: vec![OutboundMessage {
            body: "deferred".into(),
            ..OutboundMessage::default()
        }],
    });
    recv_until(&events, |e| match e {
        Event::Sent { result, .. } => Some(result.expect("send")),
        _ => None,
    });
    backend.send(Command::ReceiveMessages {
        req: backend.next_request(),
        ns,
        source: source.clone(),
        mode: ReceiveMode::PeekLock,
        count: 1,
    });
    let locked = recv_until(&events, |e| match e {
        Event::Messages {
            received: true,
            result,
            ..
        } => Some(result.expect("receive")),
        _ => None,
    });
    let deferred_seq = locked[0].sequence_number;
    backend.send(Command::ActOnLocks {
        req: backend.next_request(),
        ns,
        source: source.clone(),
        selected: vec![held(&locked[0])],
        action: LockAction::Settle(Disposition::Defer),
    });
    expect_lock_submissions(&events, 1);

    let req = backend.next_request();
    backend.send(Command::PeekMessages {
        req,
        ns,
        source: source.clone(),
        from_seq: Some(deferred_seq),
        count: 1,
    });
    let peeked = recv_until(&events, |event| match event {
        Event::Messages {
            req: reply, result, ..
        } if reply == req => Some(result.expect("peek deferred")),
        _ => None,
    });
    assert_eq!(peeked.len(), 1);
    assert_eq!(peeked[0].sequence_number, deferred_seq);
    // Floci returns the deferred row but omits its deferred state annotation.
    if !conn.use_development_emulator {
        assert_eq!(peeked[0].state, sift_core::message::MessageState::Deferred);
    }
    assert!(peeked[0].lock_token.is_none());

    backend.send(Command::ReceiveDeferred {
        req: backend.next_request(),
        ns,
        source: source.clone(),
        sequence_numbers: vec![deferred_seq],
    });
    let retrieved = recv_until(&events, |e| match e {
        Event::Messages {
            received: true,
            result,
            ..
        } => Some(result),
        _ => None,
    });
    let decode_failure =
        "Decode error: None. The receiver was closed; receive again to acquire new locks.";
    if conn.use_development_emulator
        && retrieved
            .as_ref()
            .is_err_and(|e| e.message == decode_failure)
    {
        eprintln!("Floci returned a deferred lookup reply the pinned SDK could not decode");
    } else {
        let retrieved = retrieved.expect("receive deferred");
        assert_eq!(retrieved.len(), 1);
        assert_eq!(retrieved[0].sequence_number, deferred_seq);
        backend.send(Command::ActOnLocks {
            req: backend.next_request(),
            ns,
            source: source.clone(),
            selected: vec![held(&retrieved[0])],
            action: LockAction::Settle(Disposition::Complete),
        });
        expect_lock_submissions(&events, 1);

        let req = backend.next_request();
        backend.send(Command::ReceiveDeferred {
            req,
            ns,
            source,
            sequence_numbers: vec![deferred_seq],
        });
        let missing = recv_until(&events, |event| match event {
            Event::Messages {
                req: reply, result, ..
            } if reply == req => Some(result),
            _ => None,
        });
        assert!(missing.is_err() || missing.is_ok_and(|rows| rows.is_empty()));
    }

    // Export the namespace and confirm the scratch queue is in the file.
    let export_path =
        std::env::temp_dir().join(format!("sift-export-{}.json", uuid::Uuid::new_v4()));
    backend.send(Command::ExportNamespace {
        req: backend.next_request(),
        ns,
        path: export_path.clone(),
    });
    recv_until(&events, |e| match e {
        Event::NamespaceTransfer { result, .. } => Some(result.expect("export")),
        _ => None,
    });
    let exported = std::fs::read_to_string(&export_path).expect("read export file");
    assert!(exported.contains(&queue_name));
    let _ = std::fs::remove_file(&export_path);

    backend.send(Command::Disconnect { ns });
    rt.block_on(mgmt.delete_queue(&queue_name))
        .expect("delete scratch queue");
    eprintln!("deferred peek, retrieval and export OK on '{queue_name}'");
}

#[test]
fn live_session_browse() {
    let Ok(connection_string) = std::env::var("SIFT_TEST_SB_CONNECTION_STRING") else {
        eprintln!("skipped: SIFT_TEST_SB_CONNECTION_STRING not set");
        return;
    };
    if std::env::var("SIFT_TEST_SB_MUTATE").as_deref() != Ok("1") {
        eprintln!("skipped: SIFT_TEST_SB_MUTATE != 1");
        return;
    }

    let conn = NamespaceConnection::parse(&connection_string).expect("valid connection string");
    let mgmt = ManagementClient::new(&conn).expect("management client");
    let queue_name = format!("sift-test-sess-{}", uuid::Uuid::new_v4());
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime for mgmt calls");
    // Session-enabled queue.
    rt.block_on(mgmt.create_queue(&QueueProperties {
        name: queue_name.clone(),
        requires_session: true,
        ..QueueProperties::default()
    }))
    .expect("create session queue");

    let (backend, events) = sift_backend::spawn(Arc::new(|| {}));
    let profile = NamespaceProfile::new_connection_string("live-sess-test".into());
    let ns = profile.id;
    backend.send(Command::Connect {
        req: backend.next_request(),
        profile,
        secret: SecretString::from(connection_string.as_str()),
    });
    recv_until(&events, |e| match e {
        Event::Connected { result, .. } => Some(result.expect("connect")),
        _ => None,
    });

    let queue_path = EntityPath::Queue(queue_name.clone());
    // Send two messages to session "alpha".
    backend.send(Command::SendMessages {
        req: backend.next_request(),
        ns,
        target: queue_path.clone(),
        messages: (0..2)
            .map(|i| OutboundMessage {
                body: format!("session msg {i}"),
                session_id: Some("alpha".into()),
                ..OutboundMessage::default()
            })
            .collect(),
    });
    recv_until(&events, |e| match e {
        Event::Sent { result, .. } => Some(result.expect("send")),
        _ => None,
    });

    // Browse the named session and confirm its id and messages.
    backend.send(Command::BrowseSession {
        req: backend.next_request(),
        ns,
        source: MessageSource::main(queue_path),
        session_id: Some("alpha".into()),
        count: 10,
    });
    let snapshot = recv_until(&events, |e| match e {
        Event::Session { result, .. } => Some(result.expect("browse session")),
        _ => None,
    });
    assert_eq!(snapshot.session_id, "alpha");
    assert_eq!(snapshot.messages.len(), 2);
    assert!(
        snapshot
            .messages
            .iter()
            .all(|m| m.session_id.as_deref() == Some("alpha"))
    );

    backend.send(Command::Disconnect { ns });
    rt.block_on(mgmt.delete_queue(&queue_name))
        .expect("delete scratch queue");
    eprintln!("session browse OK on '{queue_name}'");
}
