use std::sync::Arc;
use std::time::Duration;

use sift_backend::{
    Command, Disposition, EntityPath, Event, MessageSource, ReceiveMode, ReplayMode, ReplayOutcome,
    ReplayPatch, ReplayPlan, ReplayScope, ReplaySelection, ReplayTarget, RequestId,
    RouteConnection,
};
use sift_core::config::NamespaceProfile;
use sift_core::connection::NamespaceConnection;
use sift_core::message::{OutboundMessage, PropertyValue, SiftMessage};
use sift_core::secrets::SecretString;
use sift_mgmt::{ManagementClient, QueueProperties, SubscriptionProperties, TopicProperties};

use super::recv_until;

#[allow(clippy::too_many_lines)] // ordered broker assertions share a single scratch topology
pub(super) fn run(primary: &str, secondary: Option<&str>) {
    let connect = |text: &str| {
        let parsed = NamespaceConnection::parse(text).expect("valid local connection");
        assert!(parsed.use_development_emulator);
        parsed
    };
    let primary_conn = connect(primary);
    let secondary_conn = connect(secondary.unwrap_or(primary));
    if secondary.is_some() {
        assert_ne!(
            primary_conn.endpoint, secondary_conn.endpoint,
            "two-broker test needs distinct AMQP endpoints"
        );
        assert_ne!(
            primary_conn.https_base(),
            secondary_conn.https_base(),
            "management endpoints must also differ"
        );
    }
    let origin = ManagementClient::new(&primary_conn).expect("source management client");
    let destination =
        ManagementClient::new(&secondary_conn).expect("destination management client");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("fixture runtime");
    let suffix = uuid::Uuid::new_v4();
    let source_name = format!("sift-route-origin-{suffix}");
    let local_name = format!("sift-route-local-{suffix}");
    let remote_name = format!("sift-route-remote-{suffix}");
    let topic = format!("sift-route-topic-{suffix}");
    let create = |client: &ManagementClient, name: &str| {
        rt.block_on(client.create_queue(&QueueProperties {
            name: name.into(),
            lock_duration: Duration::from_secs(60),
            ..QueueProperties::default()
        }))
        .expect("create scratch queue");
    };
    for queue in [&source_name, &local_name, &remote_name] {
        create(&origin, queue);
    }
    if secondary.is_some() {
        create(&destination, &remote_name);
    }
    rt.block_on(async {
        origin
            .create_topic(&TopicProperties {
                name: topic.clone(),
                ..TopicProperties::default()
            })
            .await
            .expect("create scratch topic");
        for name in ["repair-one", "repair-two"] {
            origin
                .create_subscription(&SubscriptionProperties {
                    topic: topic.clone(),
                    name: name.into(),
                    ..SubscriptionProperties::default()
                })
                .await
                .expect("create scratch subscription");
        }
    });

    let (backend, events) = sift_backend::spawn(Arc::new(|| {}));
    let open = |label: &str, string: &str| {
        let profile = NamespaceProfile::new_connection_string(label.into());
        let identity = RouteConnection {
            ns: profile.id,
            generation: backend.next_request(),
        };
        backend.send(Command::Connect {
            req: identity.generation,
            profile,
            secret: SecretString::from(string),
        });
        recv_until(&events, |event| match event {
            Event::Connected { req, result, .. } if req == identity.generation => {
                Some(result.expect("connect"))
            }
            _ => None,
        });
        identity
    };
    let source_connection = open("routing origin", primary);
    let target_connection = open("routing destination", secondary.unwrap_or(primary));
    let main = MessageSource {
        entity: EntityPath::Queue(source_name.clone()),
        dead_letter: false,
    };
    let dlq = MessageSource {
        dead_letter: true,
        ..main.clone()
    };
    let body = vec![0, 255, 76, 200];
    let props = vec![
        ("retry".into(), PropertyValue::Bool(true)),
        ("attempt".into(), PropertyValue::Int(3)),
        ("legacy".into(), PropertyValue::String("3".into())),
        ("fingerprint".into(), PropertyValue::Binary(vec![0, 255, 1])),
    ];
    backend.send(Command::SendMessages {
        req: backend.next_request(),
        ns: source_connection.ns,
        target: main.entity.clone(),
        messages: ["copy", "move", "untouched"]
            .into_iter()
            .map(|id| OutboundMessage {
                raw_bytes: Some(body.clone()),
                message_id: Some(id.into()),
                subject: Some("original wire subject".into()),
                application_properties: props.clone(),
                ..OutboundMessage::default()
            })
            .collect(),
    });
    recv_until(&events, |event| match event {
        Event::Sent { result, .. } => Some(result.expect("send seed messages")),
        _ => None,
    });
    let receive = |source: &MessageSource, count| {
        let mut rows = Vec::<SiftMessage>::new();
        while rows.len() < count {
            backend.send(Command::ReceiveMessages {
                req: backend.next_request(),
                ns: source_connection.ns,
                source: source.clone(),
                mode: ReceiveMode::PeekLock,
                count: u32::try_from(count - rows.len()).expect("bounded fixture message count"),
            });
            let batch = recv_until(&events, |event| match event {
                Event::Messages { result, .. } => Some(result.expect("receive scratch messages")),
                _ => None,
            });
            assert!(
                !batch.is_empty(),
                "expected {count} deliveries, got {}",
                rows.len()
            );
            rows.extend(batch);
        }
        rows
    };
    let settle = |source: &MessageSource, lock_token, disposition| {
        backend.send(Command::SettleMessage {
            req: backend.next_request(),
            ns: source_connection.ns,
            source: source.clone(),
            lock_token,
            disposition,
        });
        recv_until(&events, |event| match event {
            Event::Settled { result, .. } => {
                result.expect("settle scratch delivery");
                Some(())
            }
            _ => None,
        });
    };
    for row in receive(&main, 3) {
        settle(
            &main,
            row.lock_token.expect("seed lock"),
            Disposition::DeadLetter {
                reason: Some("routing test".into()),
                description: None,
            },
        );
    }
    assert_counts(&rt, &origin, &source_name, 0, 3);
    let held = receive(&dlq, 3);
    let selection = |id: &str| {
        let row = held
            .iter()
            .find(|row| row.message_id.as_deref() == Some(id))
            .expect("held seed by message ID");
        ReplaySelection {
            sequence_number: row.sequence_number,
            lock_token: row.lock_token.clone().expect("dead-letter lock"),
        }
    };
    let replay = |connection, entity, scope, mode, patch| {
        let op = backend.next_op();
        backend.send(Command::ReplayRouted {
            op,
            source: dlq.clone(),
            plan: ReplayPlan {
                source_connection,
                target: ReplayTarget { connection, entity },
                scope,
                mode,
                patch,
            },
        });
        recv_until(&events, |event| match event {
            Event::ReplayFinished {
                op: actual, result, ..
            } if actual == op => Some(result),
            _ => None,
        })
    };
    let queue = |name: &str| EntityPath::Queue(name.into());
    let stale = RouteConnection {
        generation: RequestId(0),
        ..target_connection
    };
    let err = replay(
        stale,
        queue(&remote_name),
        ReplayScope::Selected(vec![selection("move")]),
        ReplayMode::Move,
        ReplayPatch::default(),
    )
    .expect_err("a changed connection must fail before sending");
    assert!(err.message.contains("changed"));
    let missing = replay(
        source_connection,
        queue("unlisted-replay-destination"),
        ReplayScope::Selected(vec![selection("move")]),
        ReplayMode::Move,
        ReplayPatch::default(),
    )
    .expect("no-publish receipt for missing destination");
    assert!(matches!(
        missing.entries[0].outcome,
        ReplayOutcome::Failed { .. }
    ));
    let copied = replay(
        source_connection,
        queue(&local_name),
        ReplayScope::Selected(vec![selection("copy")]),
        ReplayMode::Copy,
        ReplayPatch {
            subject: Some("reviewed route".into()),
            application_properties: vec![("legacy".into(), PropertyValue::Int(9))],
            ..ReplayPatch::default()
        },
    )
    .expect("same-connection Copy receipt");
    let ReplayOutcome::Copied { destination_id } = &copied.entries[0].outcome else {
        panic!("expected a Copy receipt: {copied:?}");
    };
    assert_counts(&rt, &origin, &local_name, 1, 0);
    let fan_out = replay(
        source_connection,
        EntityPath::Topic(topic.clone()),
        ReplayScope::Selected(vec![selection("copy")]),
        ReplayMode::Copy,
        ReplayPatch::default(),
    )
    .expect("topic Copy receipt");
    assert!(
        matches!(fan_out.entries[0].outcome, ReplayOutcome::Copied { .. }),
        "{fan_out:?}"
    );
    let moved = replay(
        target_connection,
        queue(&remote_name),
        ReplayScope::Selected(vec![selection("move")]),
        ReplayMode::Move,
        ReplayPatch::default(),
    )
    .expect("cross-connection Move receipt");
    assert!(matches!(
        moved.entries[0].outcome,
        ReplayOutcome::Published {
            completion_requested: true,
            ..
        } | ReplayOutcome::Completed { .. }
    ));
    assert_counts(&rt, &destination, &remote_name, 1, 0);
    // A Copy and a non-selected message still accept their exact original lock.
    for name in ["copy", "untouched"] {
        settle(&dlq, selection(name).lock_token, Disposition::Abandon);
    }
    assert_counts(&rt, &origin, &source_name, 0, 2);
    let bulk = replay(
        target_connection,
        queue(&remote_name),
        ReplayScope::All,
        ReplayMode::Move,
        ReplayPatch::default(),
    )
    .expect("bulk Move receipt");
    assert_eq!(bulk.entries.len(), 2, "{bulk:?}");
    assert!(bulk.stopped.is_none(), "{bulk:?}");
    assert_counts(&rt, &origin, &source_name, 0, 0);
    assert_counts(&rt, &destination, &remote_name, 3, 0);
    if secondary.is_some() {
        assert_counts(&rt, &origin, &remote_name, 0, 0);
    }

    let verify = |ns: RouteConnection, entity, count: usize| {
        backend.send(Command::PeekMessages {
            req: backend.next_request(),
            ns: ns.ns,
            source: MessageSource {
                entity,
                dead_letter: false,
            },
            from_seq: None,
            count: 10,
        });
        let rows = recv_until(&events, |event| match event {
            Event::Messages { result, .. } => {
                Some(result.expect("verify destination wire projection"))
            }
            _ => None,
        });
        assert_eq!(rows.len(), count);
        for row in rows {
            assert_eq!(row.body.bytes, body);
            assert!(row.dead_letter_reason.is_none());
            let copy = row.message_id.as_ref() == Some(destination_id);
            assert_eq!(
                row.subject.as_deref(),
                Some(if copy {
                    "reviewed route"
                } else {
                    "original wire subject"
                })
            );
            let mut expected = props.clone();
            if copy {
                expected[2].1 = PropertyValue::Int(9);
            }
            for pair in expected {
                assert!(
                    row.application_properties.contains(&pair),
                    "{:?} missing {pair:?}",
                    row.application_properties
                );
            }
        }
    };
    verify(source_connection, queue(&local_name), 1);
    verify(target_connection, queue(&remote_name), 3);
    for name in ["repair-one", "repair-two"] {
        verify(
            source_connection,
            EntityPath::Subscription {
                topic: topic.clone(),
                name: name.into(),
            },
            1,
        );
    }
    backend.send(Command::Shutdown);
    rt.block_on(origin.delete_topic(&topic))
        .expect("delete scratch topic");
    for queue in [&source_name, &local_name, &remote_name] {
        rt.block_on(origin.delete_queue(queue))
            .expect("delete scratch queue");
    }
    if secondary.is_some() {
        rt.block_on(destination.delete_queue(&remote_name))
            .expect("delete destination scratch queue");
    }
    eprintln!(
        "routed recovery passed ({})",
        if secondary.is_some() {
            "two Floci/Artemis brokers"
        } else {
            "one Floci/Artemis broker, two connections"
        }
    );
}

fn assert_counts(
    rt: &tokio::runtime::Runtime,
    client: &ManagementClient,
    name: &str,
    active: i64,
    dlq: i64,
) {
    let until = std::time::Instant::now() + Duration::from_secs(8);
    rt.block_on(async {
        loop {
            let counts = client
                .get_queue(name)
                .await
                .expect("read actual queue counts")
                .runtime
                .count_details;
            if (counts.active, counts.dead_letter) == (active, dlq) {
                break;
            }
            assert!(
                std::time::Instant::now() < until,
                "{name}: expected {active} active, {dlq} dead-letter; got {counts:?}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    });
}
