use std::net::{Shutdown, TcpStream as StdTcpStream};
use std::sync::atomic::{AtomicU8, Ordering};

use fe2o3_amqp::acceptor::{
    ConnectionAcceptor, LinkAcceptor, LinkEndpoint, ListenerConnectionHandle,
    ListenerSessionHandle, SaslAnonymousMechanism, SessionAcceptor,
};
use fe2o3_amqp::link::{DetachError, RecvError, SendError};
use fe2o3_amqp::types::definitions::Fields;
use fe2o3_amqp::types::messaging::{
    ApplicationProperties, Body, Data, DeliveryAnnotations, Message, MessageAnnotations, MessageId,
    Outcome, Properties, message::__private::Serializable,
};
use fe2o3_amqp::types::primitives::{Array, OrderedMap, SimpleValue, Value as AmqpValue};
use fe2o3_amqp::{Receiver, Sender};
use sift_core::config::ProfileEnvironment;
use time::OffsetDateTime;
use tokio::net::{TcpListener, TcpStream};

use super::*;
use crate::peek_peer::{NS, authorize, replies, requests};
use crate::publish_peer;
use crate::replay_wire::Peer;
use crate::scoped_writes::{save_binding, saved_fixture};
use crate::wire_link::WireLink;

const BILLING: &str = "orders/Subscriptions/billing";
const BILLING_ARGS: &[&str] = &["--topic", "orders", "--subscription", "billing"];
const ORDERS_ARGS: &[&str] = &["--queue", "orders"];

#[test]
#[ignore = "requires an isolated credential store"]
fn loopback_scoped_stdio_owns_only_the_saved_receiver_and_closes_on_eof() {
    let peer = Peer::bind();
    let (mut topic, secret) = saved_fixture(&peer, "orders", true);
    save_binding(&mut topic, &secret);
    refuse_open(&topic, ORDERS_ARGS);
    refuse_open(&topic, BILLING_ARGS);
    peer.assert_no_connections();

    let (mut queue, secret) = saved_fixture(&peer, "orders", false);
    save_binding(&mut queue, &secret);
    refuse_open(&queue, &["--queue", "other"]);
    refuse_open(&queue, BILLING_ARGS);
    let path = queue.dir.path().join("config.toml");
    let saved = AppConfig::load_from(&path).unwrap();
    let mut stale = saved.clone();
    stale.profiles[0].mark_credential_changed();
    stale.save_to(&path).unwrap();
    refuse_open(&queue, ORDERS_ARGS);
    saved.save_to(&path).unwrap();
    let key = queue.profile.secret_ref().unwrap();
    for changed in [
        secret.expose().replace(SECRET, "rotated-cli-secret-canary"),
        peer.secret(),
    ] {
        KeyringStore.set(&key, &SecretString::new(changed)).unwrap();
        refuse_open(&queue, ORDERS_ARGS);
    }
    KeyringStore.set(&key, &secret).unwrap();
    peer.assert_no_connections();
    // A successful Send fallback is not a receive grant.
    let denied = peer.spawn(async move |socket| {
        let mut wire = WireLink::accept(&socket).await;
        wire.use_scope("orders");
        wire.refuse_scope("orders", 401).await;
        let mut sender = wire.accept_publisher("orders").await;
        assert!(sender.deliveries.recv::<Body<AmqpValue>>().await.is_err());
        wire.assert_no_attach().await;
    });
    refuse_open(&queue, ORDERS_ARGS);
    denied.join().unwrap();
    peer.assert_no_connections();
    scoped_receive(&peer, &queue, false, false);
    scoped_receive(&peer, &queue, false, true);

    let (mut subscription, secret) = saved_fixture(&peer, BILLING, false);
    save_binding(&mut subscription, &secret);
    refuse_open(&subscription, ORDERS_ARGS);
    refuse_open(
        &subscription,
        &["--topic", "orders", "--subscription", "other"],
    );
    peer.assert_no_connections();
    scoped_receive(&peer, &subscription, true, false);
    scoped_receive(&peer, &subscription, true, true);
}

fn scoped_command(fixture: &Fixture, target: &[&str]) -> Command {
    let mut command = fixture.command(&["session", "stdio", "--timeout-ms", "10000"]);
    command.args(target).stdin(StdioPipe::piped());
    command
}

fn refuse_open(fixture: &Fixture, target: &[&str]) {
    let mut child = scoped_command(fixture, target).spawn().unwrap();
    // EOF cancels even the opening exchange. Keep the client connected until refusal.
    let _stdin = child.stdin.take().unwrap();
    let output = child.wait_with_output().unwrap();
    let status = value(&output, 3);
    assert_eq!(status["command"], "session.stdio");
    assert_eq!(status["type"], "status");
    assert_eq!(status["error"]["kind"], "authorization");
    assert_eq!(status["count"], 0);
}

fn scoped_receive(peer: &Peer, fixture: &Fixture, subscription: bool, dlq: bool) {
    let (path, audience, args, source) = if subscription {
        (
            BILLING,
            "orders%2Fsubscriptions%2Fbilling",
            BILLING_ARGS,
            "billing",
        )
    } else {
        ("orders", "orders", ORDERS_ARGS, "orders")
    };
    let task = peer.spawn(async move |socket| {
        let mut wire = WireLink::accept(&socket).await;
        wire.use_scope(audience);
        // #115 verifies on the main receiver. Main must reuse that exact link.
        let main = wire.accept_reader(path).await;
        let mut reader = if dlq {
            wire.accept_reader(&format!("{path}/$DeadLetterQueue"))
                .await
        } else {
            main
        };
        let held = reader
            .deliveries
            .send_batchable(ordinary_delivery(21, 110))
            .await
            .unwrap();
        tokio::join!(close_unsettled(reader.deliveries, held), async {
            assert!(
                reader.requests.recv::<Body<AmqpValue>>().await.is_err(),
                "unexpected management operation on held delivery"
            );
        },);
        wire.assert_no_attach().await;
    });
    let mut command = scoped_command(fixture, args);
    if dlq {
        command.args(["--source", "dead-letter"]);
    }
    let mut owner = Stdio::spawn(command);
    let approval = json!({"apply": true, "confirm_source": source});
    let rows = receive_held(&mut owner, 1, &approval);
    assert_eq!(rows[0]["sequence_number"], "21");
    if dlq {
        let destination = if subscription {
            json!({"topic": "orders"})
        } else {
            json!({"queue": "orders"})
        };
        let (items, status) = owner.request(
            2,
            "message.replay",
            json!({
                "handles": [rows[0]["handle"]], "mode": "move", "approval": approval,
                "destination_profile": fixture.profile.id, "destination": destination,
                "confirm_destination": "orders",
            }),
        );
        assert_eq!(status["error"]["kind"], "authorization", "{status}");
        assert_eq!(items, Vec::<Value>::new());
    }
    owner.finish();
    task.join().unwrap();
    peer.assert_no_connections();
}

const QUEUE: &str = "held-orders";
const DLQ: &str = "held-orders/$DeadLetterQueue";
const TOKEN_CANARY: &str = "02020202-0202-0202-0202-020202020202";
const SESSION: &str = "Exact-Session";
const DEFERRED_SEQUENCE: i64 = 9_007_199_254_740_993;
const REPLAY_SUBJECT: &str = "selected for replay";

#[test]
#[ignore = "requires an isolated credential store"]
fn loopback_session_inspection_argv_peeks_main_metadata_without_owning_a_lease() {
    inspection_argv(
        &["--queue=orders"],
        "orders",
        &json!({"kind":"queue","queue":"orders"}),
    );
}

#[test]
#[ignore = "requires an isolated credential store"]
fn loopback_subscription_inspection_argv_peeks_main_metadata_without_owning_a_lease() {
    inspection_argv(
        &["--topic=events", "--subscription=fulfillment"],
        "events/Subscriptions/fulfillment",
        &json!({"kind":"subscription","topic":"events","subscription":"fulfillment"}),
    );
}

fn inspection_argv(route: &[&str], path: &str, expected_entity: &Value) {
    let (http, probe) = http_fixture(Some(("200 OK", NS)));
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let fixture = loopback_profile(address, http);
            // Exercise the desktop's copy-only argv independently, with a real saved UUID.
            let mut command = fixture.command_with_config(&[
                "message", "peek", "--profile", &fixture.profile.id.to_string(),
            ]);
            command.args(route).args(["--source", "main", "--from-sequence", "9007199254740993",
                "--limit", "5", "--output", "jsonl"]);
            let child = tokio::task::spawn_blocking(move || command.output().unwrap());
            let peer = async {
                let (_connection, mut session, mut cbs, _socket) = accept_fixture(&listener).await;
                let (mut peeker, (mut requests, mut replies)) =
                    delivery_links(&mut session, &mut cbs, address, path).await;
                // The SDK sends an empty filter map for a non-session receiver.
                let source = peeker.source().as_ref().expect("Peek source");
                assert!(source.filter.as_ref().is_none_or(OrderedMap::is_empty));
                let fields = [
                    ("from-sequence-number", AmqpValue::Long(DEFERRED_SEQUENCE)),
                    ("message-count", AmqpValue::Int(5)),
                ];
                let id = accept_management_request(
                    &mut requests, "com.microsoft:peek-message", None, Some(peeker.name()), &fields,
                ).await;
                let message = Message::builder()
                    .properties(Properties::builder().group_id(SESSION.to_owned()).build())
                    .message_annotations(MessageAnnotations::builder()
                        .insert("x-opt-sequence-number", DEFERRED_SEQUENCE).build())
                    .data(BODY.as_bytes()).build();
                let encoded = serde_amqp::to_vec(&Serializable(message)).unwrap();
                let row = amqp_map("message", AmqpValue::Binary(encoded.into()));
                send_management_reply(&mut replies, id, 200,
                    amqp_map("messages", AmqpValue::List(vec![row]))).await;
                tokio::select! {
                    biased;
                    next = requests.recv::<Body<AmqpValue>>() => assert!(next.is_err(), "unexpected management operation after Peek"),
                    attach = session.next_incoming_attach() => assert!(attach.is_none(), "unexpected link after Peek"),
                    _ = peeker.on_detach() => {}
                }
            };
            let ((), output) = tokio::time::timeout(STDIO_WAIT, async {
                tokio::join!(peer, child)
            }).await.expect("bounded metadata-only inspection");
            assert_inspection_jsonl(&output.unwrap(), expected_entity);
            assert!(probe.recv_timeout(WAIT).unwrap().starts_with("GET /$namespaceinfo"));
            assert_eq!(listener.into_std().unwrap().accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
        });
}

fn assert_inspection_jsonl(output: &Output, expected_entity: &Value) {
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty(), "unexpected diagnostics");
    let text = std::str::from_utf8(&output.stdout).unwrap();
    assert_no_canaries(text);
    assert!(text.ends_with('\n'));
    let lines = text
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    let [item, status] = lines.as_slice() else {
        panic!("expected exactly one item and its terminal status");
    };
    for line in &lines {
        assert_eq!(line["schema_version"], 1);
        assert_eq!(line["command"], "message.peek");
    }
    assert_eq!(item["type"], "item");
    let row = &item["item"];
    assert_eq!(&row["entity"], expected_entity);
    assert_eq!(row["source"], "main");
    assert_eq!(row["session_id"], SESSION);
    assert_eq!(row["sequence_number"], "9007199254740993");
    for field in ["handle", "session_handle", "lock_token", "payload"] {
        assert!(row.get(field).is_none(), "unexpected {field}");
    }
    assert_eq!(status["type"], "status");
    assert_eq!(status["status"], "ok");
    assert_eq!(status["count"], 1);
}

#[test]
#[ignore = "requires an isolated credential store"]
fn loopback_stdio_owns_delivery_across_requests_and_releases_on_eof() {
    let (http, _probe) = http_responses([Some(("200 OK", NS)); 2]);
    run_ordinary_peer(
        http,
        |fixture| {
            let mut owner = Stdio::open(&fixture, QUEUE);
            let approval = json!({"apply": true, "confirm_source": QUEUE});
            let rows = receive_held(&mut owner, 3, &approval);
            assert_eq!(rows[0]["sequence_number"], "1");
            assert_eq!(rows[1]["sequence_number"], "2");
            assert_eq!(rows[2]["sequence_number"], "3");
            let selected = json!([rows[2]["handle"], rows[0]["handle"]]);
            let settle = json!({
                "handles": selected, "disposition": "complete", "approval": approval,
            });
            let mut foreign = Stdio::open(&fixture, QUEUE);
            let (items, status) = foreign.request(1, "message.settle", settle.clone());
            assert_eq!(items, [] as [Value; 0]);
            assert_eq!(status["error"]["kind"], "invalid_input", "{status}");
            foreign.finish();

            let (renewed, status) = owner.request(
                2,
                "message.renew",
                json!({"handles": selected, "approval": approval}),
            );
            assert_eq!(status["status"], "ok", "{status}");
            assert_eq!(renewed.len(), 2);
            let (settled, status) = owner.request(3, "message.settle", settle.clone());
            assert_eq!(status["status"], "ok", "{status}");
            assert_eq!(settled.len(), 2);
            for (index, row) in [&rows[2], &rows[0]].into_iter().enumerate() {
                assert_outcome(&renewed[index], row, "renewed");
                assert!(renewed[index]["locked_until"].is_string());
                assert_ne!(renewed[index]["locked_until"], row["locked_until"]);
                assert_outcome(&settled[index], row, "submitted");
            }
            let (items, stale) = owner.request(4, "message.settle", settle);
            assert_eq!(items, [] as [Value; 0]);
            assert_eq!(stale["error"]["kind"], "invalid_input");
            owner.finish();
        },
        async |mut deliveries, (mut requests, mut replies)| {
            let first = deliveries
                .send_batchable(ordinary_delivery(1, 110))
                .await
                .unwrap();
            let second = deliveries
                .send_batchable(ordinary_delivery(2, 110))
                .await
                .unwrap();
            let third = deliveries
                .send_batchable(ordinary_delivery(3, 110))
                .await
                .unwrap();
            for id in [3, 1] {
                reply_renewal(&mut requests, &mut replies, deliveries.name(), id).await;
            }
            assert!(matches!(third.await.unwrap(), Outcome::Accepted(_)));
            assert!(matches!(first.await.unwrap(), Outcome::Accepted(_)));
            close_unsettled(deliveries, second).await;
        },
    );
}

fn assert_outcome(result: &Value, row: &Value, expected: &str) {
    assert_eq!(result["handle"], row["handle"]);
    assert_eq!(result["sequence_number"], row["sequence_number"]);
    assert_eq!(result["outcome"], expected);
}

#[test]
#[ignore = "requires an isolated credential store"]
fn loopback_stdio_broken_settlement_pipe_requires_reconciliation() {
    let (http, _probe) = http_fixture(Some(("200 OK", NS)));
    run_ordinary_peer(
        http,
        |fixture| {
            // Read the open and receive pairs, then close only stdout.
            let mut owner = Stdio::spawn_reading(Stdio::command(&fixture, QUEUE, &[]), 4);
            let approval = json!({"apply": true, "confirm_source": QUEUE});
            let rows = receive_held(&mut owner, 1, &approval);
            assert!(matches!(
                owner.output.recv_timeout(STDIO_WAIT),
                Err(mpsc::RecvTimeoutError::Disconnected)
            ));
            owner.send_request(
                2,
                "message.settle",
                json!({
                    "handles": [rows[0]["handle"]], "disposition": "complete",
                    "approval": approval,
                }),
            );
            owner.expect_exit(6);
        },
        async |mut deliveries, _links| {
            let held = deliveries
                .send_batchable(ordinary_delivery(1, 110))
                .await
                .unwrap();
            assert!(matches!(held.await.unwrap(), Outcome::Accepted(_)));
        },
    );
}

#[test]
#[ignore = "requires an isolated credential store"]
fn loopback_stdio_timeout_keeps_confirmed_and_unattempted_settlements() {
    let (http, _probe) = http_fixture(Some(("200 OK", NS)));
    run_ordinary_peer(
        http,
        |fixture| {
            let mut command =
                fixture.command(&["session", "stdio", "--queue", QUEUE, "--timeout-ms", "5000"]);
            command.stdin(StdioPipe::piped());
            let mut owner = Stdio::spawn(command);
            let approval = json!({"apply": true, "confirm_source": QUEUE});
            let (rows, status) = owner.request(
                1,
                "message.receive_deferred",
                json!({"sequence_numbers": ["3", "4", "5"], "approval": approval}),
            );
            assert_eq!(status["status"], "ok", "{status}");
            assert_eq!(rows.len(), 3);
            let (outcomes, status) = owner.request(
                2,
                "message.settle",
                json!({
                    "handles": [rows[0]["handle"], rows[1]["handle"], rows[2]["handle"]],
                    "disposition": "complete", "approval": approval,
                }),
            );
            assert_eq!(status["error"]["kind"], "partial_or_unknown", "{status}");
            assert_eq!(outcomes.len(), 3);
            assert_outcome(&outcomes[0], &rows[0], "confirmed");
            assert_outcome(&outcomes[1], &rows[1], "unknown");
            assert_outcome(&outcomes[2], &rows[2], "not_attempted");
            owner.expect_exit(6);
        },
        async |_deliveries, (mut requests, mut replies)| {
            let id = accept_management_request(
                &mut requests,
                "com.microsoft:receive-by-sequence-number",
                None,
                None,
                &[(
                    "sequence-numbers",
                    AmqpValue::from(Array(vec![3_i64, 4, 5])),
                )],
            )
            .await;
            let messages = (3..=5).map(deferred_message).collect();
            send_management_reply(
                &mut replies,
                id,
                200,
                amqp_map("messages", AmqpValue::List(messages)),
            )
            .await;
            for sequence in [3_u8, 4] {
                let token = fe2o3_amqp::types::primitives::Uuid::from([sequence; 16]);
                let id = accept_management_request(
                    &mut requests,
                    "com.microsoft:update-disposition",
                    None,
                    None,
                    &[
                        ("lock-tokens", AmqpValue::from(Array(vec![token]))),
                        ("disposition-status", AmqpValue::from("completed")),
                    ],
                )
                .await;
                if sequence == 3 {
                    send_management_reply(&mut replies, id, 200, AmqpValue::Null).await;
                }
            }
            // Leave #4 unanswered. Neither a retry nor #5 may arrive before close.
            assert!(
                requests
                    .recv::<OrderedMap<String, AmqpValue>>()
                    .await
                    .is_err()
            );
        },
    );
}

async fn reply_renewal(requests: &mut Receiver, replies: &mut Sender, link: &str, id: u8) {
    use fe2o3_amqp::types::primitives::{Timestamp, Uuid};

    let request = accept_management_request(
        requests,
        "com.microsoft:renew-lock",
        None,
        Some(link),
        &[(
            "lock-tokens",
            AmqpValue::from(Array(vec![Uuid::from([id; 16])])),
        )],
    )
    .await;
    let renewed = OffsetDateTime::now_utc() + time::Duration::minutes(3);
    send_management_reply(
        replies,
        request,
        200,
        amqp_map(
            "expirations",
            AmqpValue::from(Array(vec![Timestamp::from(renewed)])),
        ),
    )
    .await;
}

#[cfg(windows)]
#[test]
#[ignore = "requires an isolated credential store and private console"]
fn loopback_windows_console_cancellation_releases_an_owned_delivery() {
    use std::os::windows::process::CommandExt as _;

    let (http, _probe) = http_fixture(Some(("200 OK", NS)));
    run_ordinary_peer(
        http,
        |fixture| {
            const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
            let mut command = Stdio::command(&fixture, QUEUE, &[]);
            command.creation_flags(CREATE_NEW_CONSOLE);
            let mut owner = Stdio::spawn(command);
            let approval = json!({"apply": true, "confirm_source": QUEUE});
            let rows = receive_held(&mut owner, 1, &approval);
            assert_eq!(rows[0]["sequence_number"], "1");
            assert!(
                Command::new("powershell.exe")
                    .args(["-NoProfile", "-NonInteractive", "-Command"])
                    .arg(include_str!("cancel-windows.ps1"))
                    .env("SIFT_TEST_CANCEL_PID", owner.child.id().to_string())
                    .status()
                    .unwrap()
                    .success(),
                "send Ctrl+C after acquiring a delivery on the child's isolated console",
            );
            owner.expect_close_error(130, "cancelled");
        },
        async |mut deliveries, _links| {
            let held = deliveries
                .send_batchable(ordinary_delivery(1, 110))
                .await
                .unwrap();
            close_unsettled(deliveries, held).await;
        },
    );
}

fn run_ordinary_peer(
    http: SocketAddr,
    exercise: impl FnOnce(Fixture) + Send + 'static,
    exchange: impl AsyncFnOnce(Sender, (Receiver, Sender)),
) {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let fixture = loopback_profile(address, http);
            let child = tokio::task::spawn_blocking(move || exercise(fixture));
            let peer = async {
                let (_connection, mut session, mut cbs, _socket) = accept_fixture(&listener).await;
                let (deliveries, links) =
                    delivery_links(&mut session, &mut cbs, address, QUEUE).await;
                exchange(deliveries, links).await;
            };
            tokio::time::timeout(STDIO_WAIT, async {
                let ((), child) = tokio::join!(peer, child);
                child.unwrap();
            })
            .await
            .expect("bounded owning-link exchange");
        });
}

fn receive_held(owner: &mut Stdio, count: usize, approval: &Value) -> Vec<Value> {
    let (rows, status) = owner.request(
        1,
        "message.receive",
        json!({
            "limit": count, "approval": approval,
        }),
    );
    assert_eq!(status["status"], "ok", "{status}");
    assert_eq!(rows.len(), count);
    for row in &rows {
        uuid::Uuid::parse_str(row["handle"].as_str().expect("opaque handle")).unwrap();
        assert!(row.get("lock_token").is_none() && row.get("payload").is_none());
    }
    rows
}

async fn close_unsettled(
    mut deliveries: Sender,
    unsettled: impl Future<Output = Result<Outcome, SendError>>,
) {
    tokio::select! {
        biased;
        result = unsettled => panic!("unexpected disposition before receiver close: {result:?}"),
        detach = deliveries.on_detach() => {
            assert!(matches!(detach, DetachError::ClosedByRemote), "{detach:?}");
        }
    }
    deliveries
        .close()
        .await
        .expect("acknowledge the CLI's closing detach");
}

#[test]
#[ignore = "requires an isolated credential store"]
fn loopback_stdio_replays_only_the_selected_held_dlq_delivery() {
    let (http, _origin_probe) = http_fixture(Some(("200 OK", NS)));
    let (target_http, target_probe) =
        http_responses([Some(("200 OK", NS)), Some(("200 OK", publish_peer::QUEUE))]);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let fixture = loopback_profile(origin.local_addr().unwrap(), http);
            let target_fixture =
                replay_destination(&fixture, target.local_addr().unwrap(), target_http);
            let applying = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let gate = applying.clone();
            let child = tokio::task::spawn_blocking(move || {
                exercise_held_dlq_move(&fixture, &target_fixture, &gate)
            });
            let ((), published, receipt) = tokio::time::timeout(STDIO_WAIT, async {
                tokio::join!(
                    replay_source_peer(origin),
                    replay_destination_peer(target, &applying),
                    child
                )
            })
            .await
            .expect("bounded selected held-DLQ replay");
            assert_eq!(published, MessageId::from(receipt.unwrap()));
            assert!(
                target_probe
                    .try_iter()
                    .any(|request| request.starts_with("GET /orders"))
            );
        });
}

fn exercise_held_dlq_move(
    fixture: &Fixture,
    target: &Fixture,
    applying: &std::sync::atomic::AtomicBool,
) -> String {
    let path = fixture.dir.path().join("config.toml");
    let production = AppConfig::load_from(&path).unwrap();
    let mut initial = production.clone();
    let mut origin = fixture.profile.clone();
    origin.environment = None;
    initial.upsert_profile(origin);
    initial.save_to(&path).unwrap();
    let mut owner = Stdio::open_with(fixture, QUEUE, &["--source", "dead-letter"]);
    let approval = json!({"apply": true, "confirm_source": QUEUE});
    let (rows, status) = owner.request(
        1,
        "message.receive",
        json!({"limit": 2, "include_payload": true, "approval": approval}),
    );
    assert_eq!(status["status"], "ok", "{status}");
    assert_eq!(rows[0]["sequence_number"], "21");
    assert_eq!(rows[1]["sequence_number"], "22");
    let mut replay = json!({
        "handles": [rows[1]["handle"]], "mode": "move", "destination": {"queue": "orders"},
        "destination_profile": target.profile.id, "confirm_destination": "orders",
    });
    let (preview, status) = owner.request(2, "message.replay", replay.clone());
    assert_eq!(status["status"], "ok", "{status}");
    assert_eq!(preview[0]["effect"], "preview");
    replay["approval"] = approval.clone();
    // Explicitly selecting our own UUID must not bypass a new Production guard.
    production.save_to(&path).unwrap();
    let (items, refused) = owner.request(
        3,
        "message.replay",
        json!({
            "handles": [rows[1]["handle"]], "mode": "move",
            "destination": {"queue": "orders"}, "destination_profile": fixture.profile.id,
            "approval": approval,
        }),
    );
    assert_eq!(items, [] as [Value; 0]);
    assert_eq!(refused["error"]["kind"], "authorization", "{refused}");
    initial.save_to(&path).unwrap();
    replay.as_object_mut().unwrap().remove("approval");
    replay["corrections"] = json!([{"handle": rows[1]["handle"], "body_utf8": "repaired"}]);
    let (preview, status) = owner.request(4, "message.replay", replay.clone());
    assert_eq!(status["status"], "ok", "{status}");
    let correction = &preview[0]["correction"];
    let row = &correction["rows"][0];
    assert_eq!(row["sequence_number"], "22");
    check_order_preview(row);
    assert_eq!(row["before"]["body"]["utf8"], "incorrect");
    assert_eq!(row["after"]["body"]["utf8"], "repaired");
    let mut changed = replay.clone();
    changed["review_id"] = correction["review_id"].clone();
    changed["approval"] = approval.clone();
    changed["corrections"][0]["body_utf8"] = json!("not reviewed");
    let (items, refused) = owner.request(5, "message.replay", changed);
    assert_eq!(items, [] as [Value; 0]);
    assert_eq!(refused["error"]["kind"], "invalid_input");
    assert_eq!(
        row["before"]["correlation_id"],
        json!({"type":"ulong","value":42})
    );
    assert_eq!(
        row["after"]["correlation_id"],
        row["before"]["correlation_id"]
    );
    replay["patch"] = json!({"correlation_id":"42"});
    let (preview, _) = owner.request(6, "message.replay", replay.clone());
    let updated = &preview[0]["correction"]["rows"][0];
    assert_eq!(
        updated["before"]["correlation_id"],
        row["before"]["correlation_id"]
    );
    assert_eq!(
        updated["after"]["correlation_id"],
        json!({"type":"string","value":"42"})
    );
    replay["review_id"] = preview[0]["correction"]["review_id"].clone();
    replay["approval"] = approval.clone();
    applying.store(true, Ordering::Release);
    let (report, status) = owner.request(7, "message.replay", replay.clone());
    assert_eq!(status["error"]["kind"], "partial_or_unknown", "{status}");
    assert_eq!(report.len(), 1);
    assert_eq!(report[0]["sequence_number"], "22");
    assert_eq!(report[0]["effect"], "confirmed");
    assert_eq!(report[0]["source_effect"], "submitted");
    assert_eq!(
        owner.request(8, "message.replay", replay).1["error"]["kind"],
        "invalid_input"
    );
    owner.finish();
    report[0]["destination_id"].as_str().unwrap().to_owned()
}

// The loopback peer represents the same order on an isolated held-orders
// queue. Its handles come only from this session's explicit receive.
fn check_order_preview(row: &Value) {
    let order: Value = serde_json::from_str(include_str!("order-flow.json")).unwrap();
    assert_eq!(row["before"]["message_id"], order["message"]);
    assert_eq!(row["before"]["correlation_id"], order["correlation"]);
    assert_eq!(row["sequence_number"], order["dlq"]["sequence"].to_string());
    assert_eq!(row["before"]["body"]["utf8"], order["dlq"]["body"]);
    assert_eq!(row["after"]["body"]["utf8"], order["replacement"]);
}

async fn replay_source_peer(listener: TcpListener) {
    let address = listener.local_addr().unwrap();
    let (_connection, mut session, mut cbs, _socket) = accept_fixture(&listener).await;
    let (mut deliveries, (mut requests, mut replies)) =
        delivery_links(&mut session, &mut cbs, address, DLQ).await;
    let mut unchecked = deliveries
        .send_batchable(ordinary_delivery(21, 110))
        .await
        .unwrap();
    let mut selected = ordinary_delivery(22, 110);
    selected.body = Data(b"incorrect".to_vec().into());
    selected.properties = Some(
        Properties::builder()
            .subject(REPLAY_SUBJECT)
            .message_id("order-22".to_owned())
            .correlation_id(MessageId::Ulong(42))
            .build(),
    );
    let mut selected = deliveries.send_batchable(selected).await.unwrap();
    let fields = [
        ("from-sequence-number", AmqpValue::Long(22)),
        ("message-count", AmqpValue::Int(1)),
    ];
    let probe = accept_management_request(
        &mut requests,
        "com.microsoft:peek-message",
        None,
        Some(deliveries.name()),
        &fields,
    );
    let id = tokio::select! {
        result = &mut unchecked => panic!("unchecked source delivery settled: {result:?}"),
        result = &mut selected => panic!("selected delivery settled before replay: {result:?}"),
        id = probe => id,
    };
    send_management_reply(&mut replies, id, 204, AmqpValue::Null).await;
    tokio::select! {
        result = &mut unchecked => panic!("unchecked source delivery settled: {result:?}"),
        result = selected => assert!(matches!(result.unwrap(), Outcome::Accepted(_))),
    }
    close_unsettled(deliveries, unchecked).await;
}

async fn replay_destination_peer(
    listener: TcpListener,
    applying: &std::sync::atomic::AtomicBool,
) -> MessageId {
    let address = listener.local_addr().unwrap();
    let (_connection, mut session, mut cbs, _socket) = accept_fixture(&listener).await;
    let (mut receiver, _links) =
        publish_peer::publisher_link(&mut session, &mut cbs, address).await;
    let copy = receiver
        .recv::<Data>()
        .await
        .expect("selected destination transfer");
    assert!(applying.load(Ordering::Acquire), "preview sent a transfer");
    assert_eq!(&copy.body().0[..], b"repaired");
    let properties = copy.message().properties.as_ref().unwrap();
    assert_eq!(properties.subject.as_deref(), Some(REPLAY_SUBJECT));
    assert_eq!(
        properties.correlation_id,
        Some(MessageId::from("42".to_owned()))
    );
    let id = properties.message_id.clone().expect("fresh destination ID");
    receiver
        .accept(&copy)
        .await
        .expect("acknowledge destination publication");
    let next = receiver.recv::<Data>().await;
    assert!(
        matches!(next, Err(RecvError::LinkStateError(_))),
        "unexpected second transfer: {next:?}"
    );
    id
}

#[test]
#[ignore = "requires an isolated credential store"]
#[allow(
    clippy::too_many_lines,
    reason = "one subprocess and two coordinated AMQP peers"
)]
fn loopback_replay_refuses_when_the_owning_receiver_closes_before_publish() {
    let (http, _origin_probe) = http_fixture(Some(("200 OK", NS)));
    let (target_http, target_probe) =
        http_responses([Some(("200 OK", NS)), Some(("200 OK", publish_peer::QUEUE))]);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = origin.local_addr().unwrap();
            let target_address = target.local_addr().unwrap();
            let fixture = loopback_profile(address, http);
            let target_fixture = replay_destination(&fixture, target_address, target_http);

            let (cut, before_publish) = tokio::sync::oneshot::channel();
            let (closed, wait_for_close) = mpsc::sync_channel(1);
            let child = tokio::task::spawn_blocking(move || {
                let mut owner = Stdio::open_with(&fixture, QUEUE, &["--source", "dead-letter"]);
                let approval = json!({"apply": true, "confirm_source": QUEUE});
                let (rows, status) = owner.request(
                    1,
                    "message.receive",
                    json!({
                        "limit": 1, "approval": approval,
                    }),
                );
                assert_eq!(status["status"], "ok", "{status}");
                cut.send(()).unwrap();
                wait_for_close.recv_timeout(WAIT).unwrap();
                let (receipt, status) = owner.request(
                    2,
                    "message.replay",
                    json!({
                        "handles": [rows[0]["handle"]], "mode": "copy",
                        "destination_profile": target_fixture.profile.id,
                        "destination": {"queue": "orders"}, "confirm_destination": "orders",
                        "approval": approval,
                    }),
                );
                assert_eq!(status["error"]["kind"], "failed", "{status}");
                assert_eq!(receipt[0]["effect"], "not_sent");
                assert_eq!(receipt[0]["source_effect"], "untouched");
                owner.expect_exit(4);
            });
            let originating_peer = async {
                let (_connection, mut session, mut cbs, socket) = accept_fixture(&origin).await;
                let dlq = format!("{QUEUE}/$DeadLetterQueue");
                let node = format!("amqp://{address}/{dlq}");
                authorize(&mut cbs.0, &mut cbs.1, &node).await;
                let mut deliveries = replies(&mut session, &node).await;
                authorize(&mut cbs.0, &mut cbs.1, &format!("{node}/$management")).await;
                let _requests = requests(&mut session, &format!("{dlq}/$management")).await;
                let _replies = replies(&mut session, &format!("{dlq}/$management")).await;
                let mut unsettled = deliveries
                    .send_batchable(ordinary_delivery(22, 90))
                    .await
                    .unwrap();
                tokio::select! {
                    _ = &mut unsettled => panic!("the source delivery was settled before replay"),
                    cut = before_publish => cut.unwrap(),
                }
                socket.shutdown(Shutdown::Both).unwrap();
                closed.send(()).unwrap();
            };
            let destination_peer = async {
                let (stream, _) = target.accept().await.unwrap();
                let mut connection = ConnectionAcceptor::builder()
                    .container_id("sift-cli-replay-destination")
                    .sasl_acceptor(SaslAnonymousMechanism::new())
                    .build()
                    .accept(stream)
                    .await
                    .unwrap();
                let mut session = SessionAcceptor::new()
                    .accept(&mut connection)
                    .await
                    .unwrap();
                let mut cbs = (
                    requests(&mut session, "$cbs").await,
                    replies(&mut session, "$cbs").await,
                );
                let (mut receiver, _links) =
                    publish_peer::publisher_link(&mut session, &mut cbs, target_address).await;
                assert!(
                    receiver.recv::<Body<AmqpValue>>().await.is_err(),
                    "a transfer reached the destination"
                );
            };
            tokio::time::timeout(STDIO_WAIT, async {
                let ((), (), child) = tokio::join!(originating_peer, destination_peer, child);
                child.unwrap();
            })
            .await
            .expect("bounded cross-connection replay");
            assert!(
                target_probe
                    .try_iter()
                    .any(|request| request.starts_with("GET /orders"))
            );
        });
}

fn loopback_profile(address: SocketAddr, management: SocketAddr) -> Fixture {
    Fixture::new_in_environment(
        &format!(
            "Endpoint=sb://{address};SharedAccessKeyName=fixture;SharedAccessKey={SECRET};\
             UseDevelopmentEmulator=true;ManagementEndpoint=http://{management}/"
        ),
        Some(ProfileEnvironment::Prod),
    )
}

fn replay_destination(fixture: &Fixture, address: SocketAddr, management: SocketAddr) -> Fixture {
    let mut target = loopback_profile(address, management);
    target.profile.name = "Replay target".into();
    let path = fixture.dir.path().join("config.toml");
    let mut config = AppConfig::load_from(&path).unwrap();
    config.upsert_profile(target.profile.clone());
    config.save_to(&path).unwrap();
    target
}

#[test]
#[ignore = "requires an isolated credential store"]
#[allow(
    clippy::too_many_lines,
    reason = "one ordered refusal, expiry, and loss exchange"
)]
fn loopback_expiry_refusal_and_detached_settlement_are_reported_by_the_process() {
    let (management, probe) = http_fixture(Some(("200 OK", NS)));
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let fixture = loopback_profile(address, management);
            let mut child = tokio::task::spawn_blocking(move || {
                // Let the SDK's single 60s attempt report the receiver loss before
                // the process deadline would mark the entire batch unknown.
                let mut command = fixture.command(&["session", "stdio", "--queue", QUEUE]);
                command.args(["--timeout-ms", "70000"]).stdin(StdioPipe::piped());
                let mut owner = Stdio::spawn(command);
                assert!(
                    probe
                        .recv_timeout(WAIT)
                        .unwrap()
                        .starts_with("GET /$namespaceinfo")
                );
                let receive = json!({"limit": 3, "approval": {"apply": true}});
                assert_eq!(
                    owner.request(1, "message.receive", receive.clone()).1["error"]["kind"],
                    "authorization"
                );
                let mut receive = receive;
                receive["approval"]["confirm_source"] = json!(QUEUE);
                receive["include_payload"] = json!(true);
                let (rows, status) = owner.request(2, "message.receive", receive);
                assert_eq!(status["status"], "ok", "ordinary receive: {status}");
                assert_eq!(rows.len(), 3);
                for row in &rows {
                    assert_eq!(
                        row["payload"]["data"],
                        base64::Engine::encode(&base64::engine::general_purpose::STANDARD, BODY)
                    );
                    assert!(row.get("lock_token").is_none());
                    assert!(!row.to_string().contains(TOKEN_CANARY));
                }
                let mut settle = json!({
                    "handles": [rows[0]["handle"]], "disposition": "complete",
                    "approval": {"apply": true},
                });
                assert_eq!(
                    owner.request(3, "message.settle", settle.clone()).1["error"]["kind"],
                    "authorization"
                );
                settle["approval"]["confirm_source"] = json!(QUEUE);
                let expiry = OffsetDateTime::parse(
                    rows[0]["locked_until"].as_str().unwrap(),
                    &time::format_description::well_known::Rfc3339,
                )
                .unwrap();
                if let Ok(remaining) = Duration::try_from(expiry - OffsetDateTime::now_utc()) {
                    std::thread::sleep(remaining + Duration::from_millis(50));
                }
                settle["handles"] = json!([rows[0]["handle"], rows[1]["handle"]]);
                assert_eq!(
                    owner.request(4, "message.settle", settle.clone()).1["error"]["kind"],
                    "invalid_input"
                );
                let (deferred, status) = owner.request(
                    5,
                    "message.receive_deferred",
                    json!({
                        "sequence_numbers": ["3"],
                        "approval": settle["approval"],
                    }),
                );
                assert_eq!(status["status"], "ok", "deferred receive: {status}");
                assert_eq!(deferred[0]["sequence_number"], "3");
                assert_eq!(rows[2]["sequence_number"], "4");
                settle["handles"] = json!([deferred[0]["handle"], rows[2]["handle"]]);
                let (outcomes, status) = owner.request(6, "message.settle", settle);
                assert_eq!(status["error"]["kind"], "partial_or_unknown");
                assert_eq!(outcomes.len(), 2);
                assert_outcome(&outcomes[0], &deferred[0], "unknown");
                assert_outcome(&outcomes[1], &rows[2], "unavailable");
                owner.expect_exit(6);
            });
            let phase = AtomicU8::new(0);
            let phases = [
                "accepting connection and CBS links",
                "authorizing the receiver",
                "attaching delivery and management links",
                "sending ordinary deliveries",
                "waiting for deferred retrieval",
                "returning the deferred delivery",
                "waiting for deferred settlement",
                "reading the CLI receipt after the socket closed",
            ];
            let peer = delivery_peer(&listener, address, &phase);
            tokio::select! {
                () = peer => child.await.unwrap(),
                result = &mut child => {
                    result.unwrap();
                    panic!("CLI exited before the peer cut the settlement link");
                }
                () = tokio::time::sleep(STDIO_WAIT) => {
                    panic!("bounded CLI and link fixture stalled while {}", phases[usize::from(phase.load(Ordering::Relaxed))]);
                }
            }
            assert_eq!(listener.into_std().unwrap().accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock,
                "receiver loss must not reconnect to retry or substitute another delivery");
        });
}

async fn delivery_peer(listener: &TcpListener, address: SocketAddr, phase: &AtomicU8) {
    let (_connection, mut session, mut cbs, socket) = accept_fixture(listener).await;
    let entity = format!("amqp://{address}/{QUEUE}");
    phase.store(1, Ordering::Relaxed);
    authorize(&mut cbs.0, &mut cbs.1, &entity).await;
    phase.store(2, Ordering::Relaxed);
    let mut deliveries = replies(&mut session, &entity).await;
    let (mut requests, mut replies) =
        management_links(&mut session, &mut cbs, &entity, QUEUE).await;

    phase.store(3, Ordering::Relaxed);
    let mut expired = deliveries
        .send_batchable(ordinary_delivery(1, 15))
        .await
        .unwrap();
    let mut live = deliveries
        .send_batchable(ordinary_delivery(2, 110))
        .await
        .unwrap();
    let mut remaining = deliveries
        .send_batchable(ordinary_delivery(4, 110))
        .await
        .unwrap();

    phase.store(4, Ordering::Relaxed);
    let retrieve_fields = [("sequence-numbers", AmqpValue::from(Array(vec![3_i64])))];
    let retrieve = accept_management_request(
        &mut requests,
        "com.microsoft:receive-by-sequence-number",
        None,
        None,
        &retrieve_fields,
    );
    let id = tokio::select! {
        _ = &mut expired => panic!("expired or refused delivery was settled"),
        _ = &mut live => panic!("live delivery in a refused batch was settled"),
        _ = &mut remaining => panic!("unselected delivery was settled"),
        id = retrieve => id,
    };
    phase.store(5, Ordering::Relaxed);
    let token = fe2o3_amqp::types::primitives::Uuid::from([3; 16]);
    let deferred = deferred_message(3);
    send_management_reply(
        &mut replies,
        id,
        200,
        amqp_map("messages", AmqpValue::List(vec![deferred])),
    )
    .await;
    phase.store(6, Ordering::Relaxed);
    let disposition_fields = [
        ("lock-tokens", AmqpValue::from(Array(vec![token]))),
        ("disposition-status", AmqpValue::from("completed")),
    ];
    let disposition = accept_management_request(
        &mut requests,
        "com.microsoft:update-disposition",
        None,
        None,
        &disposition_fields,
    );
    tokio::select! {
        _ = &mut expired => panic!("expired delivery reached the wire"),
        _ = &mut live => panic!("ordinary delivery reached the wire"),
        _ = &mut remaining => panic!("the second selection ran before the first result"),
        _ = disposition => {}
    }
    // The peer consumed one real management settlement request. A lost
    // reply is ambiguous regardless of whether that request changed state.
    socket.shutdown(Shutdown::Both).unwrap();
    phase.store(7, Ordering::Relaxed);
}

fn deferred_message(sequence: u8) -> AmqpValue {
    let encoded = serde_amqp::to_vec(&Serializable(ordinary_delivery(sequence, 110))).unwrap();
    AmqpValue::Map(OrderedMap::from_iter([
        (
            AmqpValue::from("message"),
            AmqpValue::Binary(encoded.into()),
        ),
        (
            AmqpValue::from("lock-token"),
            AmqpValue::Uuid([sequence; 16].into()),
        ),
    ]))
}

fn ordinary_delivery(id: u8, seconds: i64) -> Message<Data> {
    let locked_until = OffsetDateTime::now_utc() + time::Duration::seconds(seconds);
    Message::builder()
        .delivery_annotations(
            DeliveryAnnotations::builder()
                .insert("x-opt-lock-token", AmqpValue::Uuid([id; 16].into()))
                .build(),
        )
        .message_annotations(
            MessageAnnotations::builder()
                .insert("x-opt-sequence-number", i64::from(id))
                .insert(
                    "x-opt-locked-until",
                    AmqpValue::Timestamp(locked_until.into()),
                )
                .build(),
        )
        .data(BODY.as_bytes())
        .build()
}

async fn accept_fixture(
    listener: &TcpListener,
) -> (
    ListenerConnectionHandle,
    ListenerSessionHandle,
    (Receiver, Sender),
    StdTcpStream,
) {
    let (stream, _) = listener.accept().await.unwrap();
    let stream = stream.into_std().unwrap();
    let socket = stream.try_clone().unwrap();
    let mut connection = ConnectionAcceptor::builder()
        .container_id("sift-cli-lock-fixture")
        .sasl_acceptor(SaslAnonymousMechanism::new())
        .build()
        .accept(TcpStream::from_std(stream).unwrap())
        .await
        .unwrap();
    let mut session = SessionAcceptor::new()
        .accept(&mut connection)
        .await
        .unwrap();
    let cbs_requests = requests(&mut session, "$cbs").await;
    let cbs_replies = replies(&mut session, "$cbs").await;
    (connection, session, (cbs_requests, cbs_replies), socket)
}

async fn delivery_links(
    session: &mut ListenerSessionHandle,
    cbs: &mut (Receiver, Sender),
    address: SocketAddr,
    path: &str,
) -> (Sender, (Receiver, Sender)) {
    let entity = format!("amqp://{address}/{path}");
    authorize(&mut cbs.0, &mut cbs.1, &entity).await;
    let deliveries = replies(session, &entity).await;
    let management = management_links(session, cbs, &entity, path).await;
    (deliveries, management)
}

async fn management_links(
    session: &mut ListenerSessionHandle,
    cbs: &mut (Receiver, Sender),
    entity: &str,
    path: &str,
) -> (Receiver, Sender) {
    authorize(&mut cbs.0, &mut cbs.1, &format!("{entity}/$management")).await;
    let mgmt = format!("{path}/$management");
    (
        requests(session, &mgmt).await,
        replies(session, &mgmt).await,
    )
}

async fn management_reply(
    links: &mut (Receiver, Sender),
    operation: &str,
    fields: &[(&str, AmqpValue)],
    status: u16,
    body: AmqpValue,
) {
    let id = accept_management_request(&mut links.0, operation, Some(SESSION), None, fields).await;
    send_management_reply(&mut links.1, id, status, body).await;
}

async fn accept_management_request(
    requests: &mut Receiver,
    operation: &str,
    session: Option<&str>,
    associated_link: Option<&str>,
    fields: &[(&str, AmqpValue)],
) -> MessageId {
    let request = requests
        .recv::<OrderedMap<String, AmqpValue>>()
        .await
        .unwrap_or_else(|error| panic!("{operation}: {error}"));
    let properties = request.message().application_properties.as_ref().unwrap();
    assert_eq!(
        properties.get("operation"),
        Some(&SimpleValue::from(operation))
    );
    if let Some(link) = associated_link {
        assert_eq!(
            properties.get("associated-link-name"),
            Some(&SimpleValue::from(link))
        );
    }
    assert_eq!(
        request.body().get("session-id"),
        session.map(AmqpValue::from).as_ref()
    );
    for (key, value) in fields {
        assert_eq!(request.body().get(*key), Some(value));
    }
    let id = request
        .message()
        .properties
        .as_ref()
        .unwrap()
        .message_id
        .clone()
        .unwrap();
    requests.accept(&request).await.unwrap();
    id
}

async fn send_management_reply(replies: &mut Sender, id: MessageId, status: u16, body: AmqpValue) {
    replies
        .send(
            Message::builder()
                .properties(Properties::builder().correlation_id(id).build())
                .application_properties(
                    ApplicationProperties::builder()
                        .insert("status-code", status)
                        .build(),
                )
                .value(body)
                .build(),
        )
        .await
        .unwrap();
}

fn amqp_map(name: &str, value: AmqpValue) -> AmqpValue {
    AmqpValue::Map(OrderedMap::from_iter([(AmqpValue::from(name), value)]))
}

#[allow(
    clippy::too_many_lines,
    reason = "ordered exchanges on the same broker lease"
)]
async fn session_peer(listener: TcpListener, address: SocketAddr) {
    let (_connection, mut session, mut cbs, _socket) = accept_fixture(&listener).await;
    let entity = format!("amqp://{address}/{QUEUE}");
    authorize(&mut cbs.0, &mut cbs.1, &entity).await;
    let attach = session.next_incoming_attach().await.unwrap();
    let lease = OffsetDateTime::now_utc() + time::Duration::minutes(2);
    let properties = Fields::from_iter([(
        "com.microsoft:locked-until-utc".into(),
        AmqpValue::Timestamp(lease.into()),
    )]);
    let LinkEndpoint::Sender(mut deliveries) = LinkAcceptor::builder()
        .properties(properties)
        .build()
        .accept_incoming_attach(attach, &mut session)
        .await
        .unwrap()
    else {
        panic!("expected one owning session receiver");
    };
    let mut data_management = management_links(&mut session, &mut cbs, &entity, QUEUE).await;
    let message = |sequence: i64| {
        Message::builder()
            .properties(Properties::builder().group_id(SESSION.to_owned()).build())
            .delivery_annotations(
                DeliveryAnnotations::builder()
                    .insert("x-opt-lock-token", AmqpValue::Uuid([42; 16].into()))
                    .build(),
            )
            .message_annotations(
                MessageAnnotations::builder()
                    .insert("x-opt-sequence-number", sequence)
                    .insert(
                        "x-opt-locked-until",
                        AmqpValue::Timestamp((lease - time::Duration::seconds(30)).into()),
                    )
                    .build(),
            )
            .data(BODY.as_bytes())
            .build()
    };
    let encoded = serde_amqp::to_vec(&Serializable(message(42))).unwrap();
    let peek = amqp_map("message", AmqpValue::Binary(encoded.into()));
    management_reply(
        &mut data_management,
        "com.microsoft:peek-message",
        &[],
        200,
        amqp_map("messages", AmqpValue::List(vec![peek])),
    )
    .await;

    let mut state_management = management_links(&mut session, &mut cbs, &entity, QUEUE).await;
    let missing = || amqp_map("session-state", AmqpValue::Null);
    management_reply(
        &mut state_management,
        "com.microsoft:get-session-state",
        &[],
        200,
        missing(),
    )
    .await;
    let disposition = deliveries.send_batchable(message(42)).await.unwrap();
    management_reply(
        &mut data_management,
        "com.microsoft:renew-session-lock",
        &[],
        200,
        amqp_map(
            "expiration",
            AmqpValue::Timestamp((lease + time::Duration::minutes(1)).into()),
        ),
    )
    .await;
    management_reply(
        &mut data_management,
        "com.microsoft:receive-by-sequence-number",
        &[("sequence-numbers", AmqpValue::from(Array(vec![99_i64])))],
        200,
        amqp_map("messages", AmqpValue::List(Vec::new())),
    )
    .await;
    management_reply(
        &mut data_management,
        "com.microsoft:receive-by-sequence-number",
        &[("sequence-numbers", AmqpValue::from(Array(vec![98_i64])))],
        404,
        AmqpValue::Null,
    )
    .await;
    management_reply(
        &mut state_management,
        "com.microsoft:get-session-state",
        &[],
        503,
        AmqpValue::Null,
    )
    .await;
    assert!(matches!(disposition.await.unwrap(), Outcome::Accepted(_)));

    let token = fe2o3_amqp::types::primitives::Uuid::from([11; 16]);
    let encoded = serde_amqp::to_vec(&Serializable(message(DEFERRED_SEQUENCE))).unwrap();
    let deferred = AmqpValue::Map(OrderedMap::from_iter([
        (
            AmqpValue::from("message"),
            AmqpValue::Binary(encoded.into()),
        ),
        (
            AmqpValue::from("lock-token"),
            AmqpValue::Uuid(token.clone()),
        ),
    ]));
    let retrieve = accept_management_request(
        &mut data_management.0,
        "com.microsoft:receive-by-sequence-number",
        Some(SESSION),
        Some(deliveries.name()),
        &[(
            "sequence-numbers",
            AmqpValue::from(Array(vec![DEFERRED_SEQUENCE])),
        )],
    )
    .await;
    send_management_reply(
        &mut data_management.1,
        retrieve,
        200,
        amqp_map("messages", AmqpValue::List(vec![deferred])),
    )
    .await;
    management_reply(
        &mut data_management,
        "com.microsoft:update-disposition",
        &[
            ("lock-tokens", AmqpValue::from(Array(vec![token]))),
            ("disposition-status", AmqpValue::from("completed")),
        ],
        200,
        AmqpValue::Null,
    )
    .await;

    let empty = AmqpValue::Binary(Vec::<u8>::new().into());
    management_reply(
        &mut state_management,
        "com.microsoft:get-session-state",
        &[],
        200,
        missing(),
    )
    .await;
    management_reply(
        &mut state_management,
        "com.microsoft:set-session-state",
        &[("session-state", empty.clone())],
        500,
        AmqpValue::Null,
    )
    .await;
    management_reply(
        &mut state_management,
        "com.microsoft:get-session-state",
        &[],
        200,
        missing(),
    )
    .await;
    management_reply(
        &mut state_management,
        "com.microsoft:set-session-state",
        &[("session-state", empty.clone())],
        200,
        AmqpValue::Null,
    )
    .await;
    management_reply(
        &mut state_management,
        "com.microsoft:get-session-state",
        &[],
        200,
        amqp_map("session-state", empty),
    )
    .await;
    management_reply(
        &mut state_management,
        "com.microsoft:set-session-state",
        &[("session-state", AmqpValue::Null)],
        200,
        AmqpValue::Null,
    )
    .await;
    management_reply(
        &mut state_management,
        "com.microsoft:get-session-state",
        &[],
        200,
        missing(),
    )
    .await;
    let _ = deliveries.on_detach().await;
}

#[test]
#[ignore = "requires an isolated credential store"]
fn loopback_broker_session_owns_deliveries_and_distinguishes_state_results() {
    let (management, probe) = http_fixture(Some(("200 OK", NS)));
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let fixture = loopback_profile(address, management);
            let child = tokio::task::spawn_blocking(move || {
                let mut owner = Stdio::open(&fixture, QUEUE);
                assert!(
                    probe
                        .recv_timeout(WAIT)
                        .unwrap()
                        .starts_with("GET /$namespaceinfo")
                );
                exercise_session(&mut owner);
                owner.expect_exit(0);
            });
            tokio::time::timeout(STDIO_WAIT, async {
                let ((), child) = tokio::join!(Box::pin(session_peer(listener, address)), child);
                child.unwrap();
            })
            .await
            .expect("bounded session peer");
        });
}

#[allow(clippy::too_many_lines, reason = "one ordered subprocess conversation")]
fn exercise_session(owner: &mut Stdio) {
    let approval = json!({"apply": true, "confirm_source": QUEUE});
    let (rows, status) = owner.request(
        1,
        "session.accept",
        json!({
            "session_id": SESSION, "limit": 1, "approval": approval,
        }),
    );
    assert_eq!(status["status"], "ok", "{status}");
    assert_eq!(rows[0]["session_id"], SESSION);
    assert_eq!(rows[1]["sequence_number"], "42");
    assert!(rows[1].get("handle").is_none());
    let lease = &rows[0]["session_handle"];
    let state_read = json!({"session_handle": lease, "include_payload": true});
    let mut state_set = json!({"session_handle": lease, "data_base64": ""});
    assert_eq!(
        owner.request(2, "session.state_set", state_set.clone()).0[0]["outcome"],
        "preview"
    );
    state_set["approval"] = approval.clone();
    state_set["confirm_session"] = json!(SESSION.to_ascii_lowercase());
    assert_eq!(
        owner.request(3, "session.state_set", state_set.clone()).1["error"]["kind"],
        "authorization"
    );
    state_set["confirm_session"] = json!(SESSION);
    let (received, status) = owner.request(
        4,
        "session.receive",
        json!({
            "session_handle": lease, "limit": 1, "approval": approval,
        }),
    );
    assert_eq!(status["status"], "ok", "{status}");
    let parse_deadline = |row: &Value| {
        OffsetDateTime::parse(
            row["locked_until"].as_str().unwrap(),
            &time::format_description::well_known::Rfc3339,
        )
        .unwrap()
    };
    assert_eq!(
        parse_deadline(&rows[0]) - parse_deadline(&received[0]),
        time::Duration::seconds(30)
    );
    let (renewed, status) = owner.request(
        5,
        "session.renew",
        json!({
            "session_handle": lease, "approval": approval,
        }),
    );
    assert_eq!(status["status"], "ok");
    assert_eq!(renewed[0]["outcome"], "renewed");
    assert_ne!(renewed[0]["locked_until"], rows[0]["locked_until"]);
    let (empty, status) = owner.request(
        6,
        "session.receive_deferred",
        json!({"session_handle": lease, "sequence_numbers": ["99"], "approval": approval}),
    );
    assert_eq!(status["status"], "ok", "{status}");
    assert_eq!(empty, [] as [Value; 0]);
    let (missing_delivery, status) = owner.request(
        7,
        "session.receive_deferred",
        json!({"session_handle": lease, "sequence_numbers": ["98"], "approval": approval}),
    );
    assert_eq!(status["error"]["kind"], "not_found", "{status}");
    assert_eq!(missing_delivery, [] as [Value; 0]);
    let (unavailable_state, status) = owner.request(8, "session.state_read", state_read.clone());
    assert_eq!(status["error"]["kind"], "failed", "{status}");
    assert_eq!(unavailable_state, [] as [Value; 0]);
    let mut settle = json!({
        "session_handle": lease, "handle": received[0]["handle"], "disposition": "complete",
        "approval": approval,
    });
    assert_eq!(
        owner.request(9, "session.settle", settle.clone()).0[0]["outcome"],
        "submitted"
    );
    let mut lookup = json!({
        "session_handle": received[0]["handle"], "sequence_numbers": ["9007199254740993"],
        "approval": approval,
    });
    let (items, refusal) = owner.request(10, "session.receive_deferred", lookup.clone());
    assert_eq!(items, [] as [Value; 0]);
    assert_eq!(refusal["error"]["kind"], "invalid_input");
    lookup["session_handle"] = lease.clone();
    let (deferred, status) = owner.request(11, "session.receive_deferred", lookup);
    assert_eq!(status["status"], "ok", "{status}");
    assert_eq!(deferred.len(), 1);
    assert_eq!(deferred[0]["sequence_number"], "9007199254740993");
    assert_ne!(deferred[0]["handle"], received[0]["handle"]);
    settle["handle"] = deferred[0]["handle"].clone();
    let (settled, status) = owner.request(12, "session.settle", settle);
    assert_eq!(status["status"], "ok", "{status}");
    assert_outcome(&settled[0], &deferred[0], "confirmed");
    assert_eq!(
        owner
            .request(13, "session.state_read", state_read.clone())
            .0[0]["state"],
        "missing"
    );
    assert_eq!(
        owner.request(14, "session.state_set", state_set.clone()).1["error"]["kind"],
        "partial_or_unknown"
    );
    assert_eq!(
        owner.request(15, "session.state_set", state_set.clone()).1["status"],
        "error"
    );
    assert_eq!(
        owner
            .request(16, "session.state_read", state_read.clone())
            .0[0]["state"],
        "missing"
    );
    assert_eq!(
        owner.request(17, "session.state_set", state_set).0[0]["outcome"],
        "confirmed"
    );
    let (empty, status) = owner.request(18, "session.state_read", state_read.clone());
    assert_eq!(status["status"], "ok");
    assert_eq!(empty[0]["state"], "present");
    assert_eq!(empty[0]["payload"]["data"], "");
    assert_eq!(
        owner
            .request(
                19,
                "session.state_clear",
                json!({
                    "session_handle": lease, "approval": approval, "confirm_session": SESSION,
                })
            )
            .0[0]["outcome"],
        "confirmed"
    );
    assert_eq!(
        owner.request(20, "session.state_read", state_read).0[0]["state"],
        "missing"
    );
    assert_eq!(
        owner
            .request(
                21,
                "session.release",
                json!({
                    "session_handle": lease, "approval": approval,
                })
            )
            .0[0]["outcome"],
        "released_locally"
    );
}
