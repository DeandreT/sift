use std::sync::Arc;
use std::time::Duration;

use azservicebus::authorization::AzureNamedKeyCredential;
use azservicebus::{
    ServiceBusClient, ServiceBusClientOptions, ServiceBusMessage, ServiceBusReceiverOptions,
    ServiceBusSenderOptions, SubQueue,
};
use fe2o3_amqp_types::primitives::SimpleValue;
use sift_backend::{
    Command, Disposition, EntityPath, Event, MessageSource, ReceiveMode, ReplayOutcome,
    ReplaySelection,
};
use sift_core::config::NamespaceProfile;
use sift_core::connection::NamespaceConnection;
use sift_core::secrets::SecretString;
use sift_mgmt::{ManagementClient, QueueProperties};

use super::recv_until;

#[allow(clippy::too_many_lines)] // linear end-to-end scenario
pub(super) fn selective_replay_preserves_wire_and_unselected_locks(connection_string: &str) {
    let conn = NamespaceConnection::parse(connection_string).expect("Floci connection");
    assert!(conn.use_development_emulator);
    let mgmt = ManagementClient::new(&conn).expect("management client");
    let queue = format!("sift-test-typed-{}", uuid::Uuid::new_v4());
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let mut client = rt.block_on(async {
        mgmt.create_queue(&QueueProperties {
            name: queue.clone(),
            lock_duration: Duration::from_secs(20),
            ..QueueProperties::default()
        })
        .await
        .expect("create scratch queue");
        let mut client = ServiceBusClient::unsecured()
            .new_from_named_key_credential(
                format!("127.0.0.1:{}", conn.endpoint.port().expect("broker port")),
                AzureNamedKeyCredential::new("RootManageSharedAccessKey", "devkey"),
                ServiceBusClientOptions::default(),
            )
            .await
            .expect("connect seed client");
        let mut sender = client
            .create_sender(&queue, ServiceBusSenderOptions::default())
            .await
            .expect("seed sender");
        let mut message = ServiceBusMessage::new(vec![0, 255, 76]);
        message.set_message_id("original").expect("message id");
        let props = message.application_properties_mut().get_or_insert_default();
        props.0.insert("attempt".to_owned(), SimpleValue::Int(3));
        props.0.insert("retry".to_owned(), SimpleValue::Bool(true));
        sender
            .send_message(message)
            .await
            .expect("send typed message");
        for (id, body) in [
            ("untouched", b"leave me".as_slice()),
            ("also-selected", b"second replay".as_slice()),
        ] {
            let mut message = ServiceBusMessage::new(body.to_vec());
            message.set_message_id(id).expect("message id");
            sender.send_message(message).await.expect("send seed");
        }
        sender.dispose().await.expect("close seed sender");
        client
    });

    let (backend, events) = sift_backend::spawn(Arc::new(|| {}));
    let profile = NamespaceProfile::new_connection_string("resubmit-wire-test".into());
    let ns = profile.id;
    backend.send(Command::Connect {
        req: backend.next_request(),
        profile,
        secret: SecretString::from(connection_string),
    });
    recv_until(&events, |e| match e {
        Event::Connected { result, .. } => Some(result.expect("Sift connects")),
        _ => None,
    });
    let target = EntityPath::Queue(queue.clone());
    let main = MessageSource {
        entity: target.clone(),
        dead_letter: false,
    };
    let receive = |source: &MessageSource| {
        let mut rows = Vec::new();
        while rows.len() < 3 {
            backend.send(Command::ReceiveMessages {
                req: backend.next_request(),
                ns,
                source: source.clone(),
                mode: ReceiveMode::PeekLock,
                count: 3,
            });
            let batch = recv_until(&events, |e| match e {
                Event::Messages { result, .. } => Some(result.expect("receive seeds")),
                _ => None,
            });
            assert!(
                !batch.is_empty(),
                "expected 3 deliveries, got {}",
                rows.len()
            );
            rows.extend(batch);
        }
        rows
    };
    let settle = |source: &MessageSource, lock_token: String, disposition: Disposition| {
        backend.send(Command::SettleMessage {
            req: backend.next_request(),
            ns,
            source: source.clone(),
            lock_token,
            disposition,
        });
        recv_until(&events, |e| match e {
            Event::Settled { result, .. } => {
                result.expect("settle seed");
                Some(())
            }
            _ => None,
        });
    };
    for row in receive(&main) {
        settle(
            &main,
            row.lock_token.expect("seed lock"),
            Disposition::DeadLetter {
                reason: Some("test seed".into()),
                description: None,
            },
        );
    }
    let dlq = MessageSource {
        entity: target.clone(),
        dead_letter: true,
    };
    let dlq_rows = receive(&dlq);
    let lock_deadline = dlq_rows
        .iter()
        .map(|row| row.locked_until.expect("Floci reports its lock deadline"))
        .max()
        .expect("held dead-letter deliveries");
    let selection = |id| {
        let row = dlq_rows
            .iter()
            .find(|row| row.message_id.as_deref() == Some(id))
            .expect("DLQ seed");
        ReplaySelection {
            sequence_number: row.sequence_number,
            lock_token: row.lock_token.clone().expect("DLQ lock"),
        }
    };
    let original = selection("original");
    let untouched = selection("untouched");
    let second = selection("also-selected");
    let stale = ReplaySelection {
        lock_token: untouched.lock_token.clone(),
        sequence_number: untouched.sequence_number.wrapping_add(1),
    };
    let replay = |selected| {
        let op = backend.next_op();
        backend.send(Command::ReplaySelected {
            op,
            ns,
            source: dlq.clone(),
            selected,
        });
        recv_until(&events, |event| match event {
            Event::ReplayFinished {
                op: actual, result, ..
            } if actual == op => Some(result.expect("replay report")),
            _ => None,
        })
    };
    let report = replay(vec![original.clone(), stale.clone(), second.clone()]);
    assert_eq!(report.destination, target);
    let [first_entry, stale_entry, second_entry] = report.entries.as_slice() else {
        panic!("expected three outcomes");
    };
    assert_eq!(first_entry.selection, original);
    assert_eq!(stale_entry.selection, stale);
    assert_eq!(second_entry.selection, second);
    let (
        ReplayOutcome::Published {
            destination_id: first_id,
            completion_requested: true,
        },
        ReplayOutcome::Published {
            destination_id: second_id,
            completion_requested: true,
        },
    ) = (&first_entry.outcome, &second_entry.outcome)
    else {
        panic!(
            "expected two accepted publishes with unconfirmed Floci settlement: {:?}",
            report.entries
        );
    };
    assert!(matches!(stale_entry.outcome, ReplayOutcome::Failed { .. }));
    let repeated = replay(vec![original, second]);
    assert!(
        repeated
            .entries
            .iter()
            .all(|entry| matches!(entry.outcome, ReplayOutcome::Failed { .. }))
    );

    // Floci peek omits locked rows. Release the untouched original explicitly
    // using its pre-existing token, then verify it is the only original left.
    // Replay itself must neither settle that delivery nor lose its lock.
    settle(&dlq, untouched.lock_token, Disposition::Abandon);
    backend.send(Command::PeekMessages {
        req: backend.next_request(),
        ns,
        source: dlq,
        from_seq: None,
        count: 10,
    });
    let remaining = recv_until(&events, |e| match e {
        Event::Messages { result, .. } => Some(result.expect("peek DLQ after resubmit")),
        _ => None,
    });
    let [remaining] = remaining.as_slice() else {
        panic!("only the untouched original should remain: {remaining:?}");
    };
    assert_eq!(remaining.message_id.as_deref(), Some("untouched"));
    assert_eq!(remaining.body.bytes.as_slice(), b"leave me");
    backend.send(Command::PeekMessages {
        req: backend.next_request(),
        ns,
        source: main,
        from_seq: None,
        count: 10,
    });
    let published = recv_until(&events, |e| match e {
        Event::Messages { result, .. } => Some(result.expect("peek replay destination")),
        _ => None,
    });
    let mut ids: Vec<_> = published
        .iter()
        .map(|row| row.message_id.as_deref().expect("replay id"))
        .collect();
    ids.sort_unstable();
    let mut expected = [first_id.as_str(), second_id.as_str()];
    expected.sort_unstable();
    assert_eq!(
        ids, expected,
        "exactly two copies, even after retrying the same locks"
    );

    backend.send(Command::Shutdown);
    assert!(
        matches!(
            events.recv_timeout(Duration::from_secs(15)),
            Err(crossbeam_channel::RecvTimeoutError::Disconnected)
        ),
        "the original receiver must close before checking for hidden locked rows"
    );
    rt.block_on(async {
        // A detach alone hides unsettled Floci deliveries until their deadlines.
        // Give the broker time to return any originals that were not completed.
        let after_redelivery = lock_deadline + time::Duration::seconds(2);
        let remaining_wait = Duration::try_from(after_redelivery - time::OffsetDateTime::now_utc())
            .unwrap_or_default();
        tokio::time::sleep(remaining_wait).await;
        let mut dead_letter_receiver = client
            .create_receiver_for_queue(
                &queue,
                ServiceBusReceiverOptions {
                    sub_queue: SubQueue::DeadLetter,
                    ..ServiceBusReceiverOptions::default()
                },
            )
            .await
            .expect("verification DLQ receiver");
        let source_rows = dead_letter_receiver
            .peek_messages(10, Some(0))
            .await
            .expect("peek source after releasing locks");
        let [row] = source_rows.as_slice() else {
            panic!("only the untouched original should remain after lock expiry: {source_rows:?}");
        };
        assert_eq!(row.message_id().as_deref(), Some("untouched"));
        dead_letter_receiver
            .dispose()
            .await
            .expect("close verification DLQ receiver");

        let mut receiver = client
            .create_receiver_for_queue(&queue, ServiceBusReceiverOptions::default())
            .await
            .expect("verification receiver");
        let mut relayed = None;
        for _ in 0..2 {
            let message = receiver
                .receive_message_with_max_wait_time(Duration::from_secs(5))
                .await
                .expect("receive replay")
                .expect("replay delivered");
            if message.message_id().as_deref() == Some(first_id.as_str()) {
                relayed = Some(message);
            } else {
                assert_eq!(message.message_id().as_deref(), Some(second_id.as_str()));
                assert_eq!(message.body().expect("second body"), b"second replay");
            }
        }
        let relayed = relayed.expect("typed replay");
        let props = relayed
            .application_properties()
            .expect("relayed properties");
        assert_eq!(props.0.get("attempt"), Some(&SimpleValue::Int(3)));
        assert_eq!(props.0.get("retry"), Some(&SimpleValue::Bool(true)));
        assert_eq!(relayed.body().expect("data body"), &[0, 255, 76]);
        let id = relayed.message_id().expect("fresh message ID");
        assert_ne!(id.as_ref(), "original");
        assert!(relayed.dead_letter_reason().is_none());
        receiver.dispose().await.expect("close receiver");
        client.dispose().await.expect("close seed client");
        mgmt.delete_queue(&queue)
            .await
            .expect("delete scratch queue");
    });
    eprintln!("selective replay round trip OK on '{queue}'");
}
