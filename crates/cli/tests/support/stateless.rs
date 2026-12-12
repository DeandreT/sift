use super::*;

use fe2o3_amqp::acceptor::{ConnectionAcceptor, SaslAnonymousMechanism, SessionAcceptor};
use fe2o3_amqp::types::messaging::{
    ApplicationProperties, Body, Message, Properties, message::__private::Deserializable,
};
use fe2o3_amqp::types::primitives::{Array, OrderedMap, SimpleValue, Value as Amqp};
use peek_peer::{NS, authorize_with_token, replies, requests};
use publish_peer::QUEUE;
use vault_free_publish::{ProcessFixture, assert_no_connection, loopback_credential};

const SEQUENCE: i64 = 9_007_199_254_740_993;
const TEMPLATE: &str = r#"{"format":"sift-message","version":3,"body":{"encoding":"base64","data":"AP+A"},"application_properties":[{"name":"flag","value":{"type":"bool","value":true}}]}"#;

#[derive(Clone, Copy)]
enum ScheduledOp {
    Schedule,
    Cancel,
    Rejected,
    LostReply,
}

async fn scheduled_peer(
    listener: tokio::net::TcpListener,
    op: ScheduledOp,
    sequence: i64,
    token: Option<&str>,
) {
    let target = format!("amqp://{}/orders", listener.local_addr().unwrap());
    let (stream, _) = listener.accept().await.unwrap();
    let stream = stream.into_std().unwrap();
    let disconnect = stream.try_clone().unwrap();
    let mut connection = ConnectionAcceptor::builder()
        .container_id("sift-cli-scheduled-fixture")
        .sasl_acceptor(SaslAnonymousMechanism::new())
        .build()
        .accept(tokio::net::TcpStream::from_std(stream).unwrap())
        .await
        .unwrap();
    let mut session = SessionAcceptor::new()
        .accept(&mut connection)
        .await
        .unwrap();
    let mut cbs = requests(&mut session, "$cbs").await;
    let mut cbs_replies = replies(&mut session, "$cbs").await;
    authorize_with_token(&mut cbs, &mut cbs_replies, &target, token).await;
    let _send_link = requests(&mut session, &target).await;
    authorize_with_token(
        &mut cbs,
        &mut cbs_replies,
        &format!("{target}/$management"),
        token,
    )
    .await;
    let mut operations = requests(&mut session, "orders/$management").await;
    let mut responses = replies(&mut session, "orders/$management").await;
    let request = operations.recv::<OrderedMap<String, Amqp>>().await.unwrap();
    let operation = request
        .message()
        .application_properties
        .as_ref()
        .unwrap()
        .get("operation");
    let id = request
        .message()
        .properties
        .as_ref()
        .unwrap()
        .message_id
        .clone()
        .unwrap();
    let mut body = OrderedMap::new();
    let sequences = Amqp::Array(Array(vec![Amqp::Long(sequence)]));
    let expected = if matches!(op, ScheduledOp::Schedule) {
        expect_schedule_message(request.body());
        body.insert("sequence-numbers".to_owned(), sequences);
        "com.microsoft:schedule-message"
    } else {
        assert_eq!(request.body().get("sequence-numbers"), Some(&sequences));
        "com.microsoft:cancel-scheduled-message"
    };
    assert_eq!(operation, Some(&SimpleValue::from(expected)));
    operations.accept(&request).await.unwrap();
    if matches!(op, ScheduledOp::LostReply) {
        disconnect.shutdown(std::net::Shutdown::Both).unwrap();
        return;
    }
    let status = if matches!(op, ScheduledOp::Rejected) {
        404_u16
    } else {
        200
    };
    responses
        .send(
            Message::builder()
                .properties(Properties::builder().correlation_id(id).build())
                .application_properties(
                    ApplicationProperties::builder()
                        .insert("status-code", status)
                        .build(),
                )
                .value(Amqp::Map(
                    body.into_iter()
                        .map(|(key, value)| (Amqp::String(key), value))
                        .collect(),
                ))
                .build(),
        )
        .await
        .unwrap();
    if let Ok(Ok(_)) = tokio::time::timeout(
        Duration::from_secs(2),
        operations.recv::<OrderedMap<String, Amqp>>(),
    )
    .await
    {
        panic!("the client retried the scheduled mutation");
    }
}

fn expect_schedule_message(body: &OrderedMap<String, Amqp>) {
    let Some(Amqp::List(rows)) = body.get("messages") else {
        panic!("expected scheduled messages")
    };
    let [Amqp::Map(row)] = rows.as_slice() else {
        panic!("expected exactly one scheduled message")
    };
    let Some(Amqp::Binary(encoded)) = row.get(&Amqp::String("message".into())) else {
        panic!("expected encoded message")
    };
    let Deserializable(message): Deserializable<Message<Body<Amqp>>> =
        serde_amqp::from_slice(encoded.as_ref()).unwrap();
    let Body::Data(data) = message.body else {
        panic!("expected data body")
    };
    assert_eq!(data[0].0.as_ref(), &[0, 255, 128]);
    assert_eq!(
        message.application_properties.as_ref().unwrap().get("flag"),
        Some(&SimpleValue::Bool(true))
    );
    let timestamp = time::macros::datetime!(2099-01-01 00:00 UTC).unix_timestamp() * 1000;
    let schedule =
        fe2o3_amqp::types::messaging::annotations::OwnedKey::from("x-opt-scheduled-enqueue-time");
    assert!(
        message
            .message_annotations
            .unwrap()
            .iter()
            .any(|(key, value)| {
                key == &schedule
                    && matches!(value, Amqp::Timestamp(at) if at.milliseconds() == timestamp)
            })
    );
}

#[test]
#[ignore = "requires a disposable OS credential store; no live broker"]
fn stateless_loopback_schedules_and_cancels_exactly_once() {
    let peer = ScheduleLoopback::new();
    let (amqp, http) = peer.addresses();
    let fixture = Fixture::new_in_environment(
        &format!(
            "Endpoint=sb://{amqp};SharedAccessKeyName=dev;SharedAccessKey={SECRET};UseDevelopmentEmulator=true;ManagementEndpoint=http://{http}/"
        ),
        Some(ProfileEnvironment::Prod),
    );
    std::fs::write(fixture.dir.path().join("message.json"), TEMPLATE).unwrap();
    peer.check(None, |args, _| {
        fixture
            .command(args)
            .current_dir(fixture.dir.path())
            .output()
            .unwrap()
    });
}

#[test]
fn stateless_loopback_schedules_and_cancels_without_vault() {
    let peer = ScheduleLoopback::new();
    let (amqp, http) = peer.addresses();
    let (credential, token) = loopback_credential(amqp, http);
    let fixture = ProcessFixture::new(&credential, TEMPLATE);
    peer.check(Some(&token), |args, apply| {
        fixture.run(args, apply.then_some(credential.as_str()))
    });
}

struct ScheduleLoopback {
    http: TcpListener,
    amqp: TcpListener,
}

impl ScheduleLoopback {
    fn new() -> Self {
        Self {
            http: TcpListener::bind("127.0.0.1:0").unwrap(),
            amqp: TcpListener::bind("127.0.0.1:0").unwrap(),
        }
    }

    fn addresses(&self) -> (SocketAddr, SocketAddr) {
        (
            self.amqp.local_addr().unwrap(),
            self.http.local_addr().unwrap(),
        )
    }

    fn check(&self, token: Option<&str>, run: impl Fn(&[&str], bool) -> Output) {
        let schedule = [
            "message",
            "schedule",
            "--queue",
            "orders",
            "--at",
            "2099-01-01T00:00:00Z",
            "--file",
            "message.json",
        ];
        let receipt = self.step(&schedule, ScheduledOp::Schedule, SEQUENCE, token, &run);
        let scheduled = receipt["sequence_number"].as_str().unwrap();
        self.step(
            &[
                "message",
                "cancel-scheduled",
                "--queue",
                "orders",
                "--sequence",
                scheduled,
            ],
            ScheduledOp::Cancel,
            SEQUENCE,
            token,
            &run,
        );
        // Fault cases address different sequences, so they cannot be retries of the confirmed cancellation.
        for (op, sequence) in [
            (ScheduledOp::Rejected, SEQUENCE + 1),
            (ScheduledOp::LostReply, SEQUENCE + 2),
        ] {
            self.step(
                &[
                    "message",
                    "cancel-scheduled",
                    "--queue",
                    "orders",
                    "--sequence",
                    &sequence.to_string(),
                ],
                op,
                sequence,
                token,
                &run,
            );
        }
    }

    fn step(
        &self,
        args: &[&str],
        op: ScheduledOp,
        sequence: i64,
        token: Option<&str>,
        run: &impl Fn(&[&str], bool) -> Output,
    ) -> Value {
        let preview = run(args, false);
        assert_eq!(value(&preview, 0)["items"][0]["effect"], "preview");
        let denied = run(
            &[args, &["--apply", "--confirm-destination", "other"]].concat(),
            false,
        );
        assert_eq!(value(&denied, 3)["error"]["kind"], "authorization");
        assert_no_connection(&self.http);
        assert_no_connection(&self.amqp);

        let expected_token = token.map(str::to_owned);
        let seen = serve_http(
            self.http.try_clone().unwrap(),
            [Some(("200 OK", NS)), Some(("200 OK", QUEUE))],
            expected_token.clone(),
        );
        let amqp = self.amqp.try_clone().unwrap();
        amqp.set_nonblocking(true).unwrap();
        let peer = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                let listener = tokio::net::TcpListener::from_std(amqp).unwrap();
                tokio::time::timeout(
                    WAIT,
                    scheduled_peer(listener, op, sequence, expected_token.as_deref()),
                )
                .await
                .unwrap();
            });
        });
        let output = run(
            &[
                args,
                &[
                    "--apply",
                    "--confirm-destination",
                    "orders",
                    "--timeout-ms",
                    "4000",
                ],
            ]
            .concat(),
            true,
        );
        for bytes in [&output.stdout, &output.stderr] {
            let text = String::from_utf8_lossy(bytes);
            assert!(!text.contains("SharedAccessSignature"));
            assert!(token.is_none_or(|token| !text.contains(token)));
        }
        let (code, effect) = match op {
            ScheduledOp::Schedule | ScheduledOp::Cancel => (0, "confirmed"),
            ScheduledOp::Rejected => (4, "not_sent"),
            ScheduledOp::LostReply => (6, "unknown"),
        };
        let item = value(&output, code)["items"][0].clone();
        assert_eq!(item["sequence_number"], sequence.to_string());
        assert_eq!(item["effect"], effect);
        assert!(
            seen.recv_timeout(WAIT)
                .unwrap()
                .starts_with("GET /$namespaceinfo?")
        );
        assert!(seen.recv_timeout(WAIT).unwrap().starts_with("GET /orders?"));
        peer.join().unwrap();
        assert_no_connection(&self.http);
        assert_no_connection(&self.amqp);
        item
    }
}

struct LocalBroker {
    fixture: Fixture,
    secret: String,
    rt: tokio::runtime::Runtime,
    management: ManagementClient,
    queues: Vec<String>,
}

impl LocalBroker {
    fn new() -> Self {
        let secret = std::env::var("SIFT_TEST_FLOCI_CONNECTION_STRING").unwrap();
        let parsed = NamespaceConnection::parse(&secret).unwrap();
        assert!(parsed.use_development_emulator);
        assert_eq!(parsed.endpoint.host_str(), Some("127.0.0.1"));
        assert_eq!(parsed.https_base().host_str(), Some("127.0.0.1"));
        let fixture = Fixture::new(&secret);
        std::fs::write(fixture.dir.path().join("stateless.json"), TEMPLATE).unwrap();
        Self {
            fixture,
            secret,
            rt: tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap(),
            management: ManagementClient::new(&parsed).unwrap(),
            queues: Vec::new(),
        }
    }

    fn queue(&mut self, suffix: &str, count: usize) -> String {
        let queue = format!("sift-cli-{}-{suffix}", self.fixture.profile.id.simple());
        self.rt
            .block_on(self.management.create_queue(&QueueProperties {
                name: queue.clone(),
                ..QueueProperties::default()
            }))
            .unwrap();
        self.queues.push(queue.clone());
        let template = self.fixture.dir.path().join("stateless.json");
        for _ in 0..count {
            self.run(
                &queue,
                "send",
                &["--file", template.to_str().unwrap(), "--apply"],
                0,
            );
        }
        self.expect(&queue, (i64::try_from(count).unwrap(), 0));
        queue
    }

    fn run(&self, queue: &str, operation: &str, args: &[&str], exit: i32) -> Value {
        let command = [&["message", operation, "--queue", queue][..], args].concat();
        let output = self.fixture.command(&command).output().unwrap();
        value(&output, exit)
    }

    fn expect(&self, queue: &str, expected: (i64, i64)) {
        wait_counts(
            || {
                let q = self.rt.block_on(self.management.get_queue(queue)).unwrap();
                (
                    q.runtime.count_details.active,
                    q.runtime.count_details.dead_letter,
                )
            },
            expected,
        );
    }

    fn dead_letters(&self, queue: &str, count: u32) {
        let backend = seed_dead_letters(&self.fixture, &self.secret, queue, count);
        self.expect(queue, (0, i64::from(count)));
        backend.send(BrokerCommand::Shutdown);
    }
}

impl Drop for LocalBroker {
    fn drop(&mut self) {
        for queue in &self.queues {
            let _ = self.rt.block_on(self.management.delete_queue(queue));
        }
    }
}

#[test]
#[ignore = "requires a disposable OS credential store and Floci"]
fn stateless_floci_resends_an_exact_row_and_bounds_removal() {
    let mut broker = LocalBroker::new();
    let source = broker.queue("source", 3);
    let destination = broker.queue("target", 0);
    let page = broker.run(&source, "peek", &["--limit", "3"], 0);
    let sequence = page["items"][1]["sequence_number"].as_str().unwrap();
    let sent = broker.run(
        &source,
        "resend",
        &[
            "--sequence",
            sequence,
            "--to-queue",
            &destination,
            "--apply",
        ],
        0,
    );
    assert_eq!(sent["items"][0]["effect"], "confirmed");
    assert_eq!(sent["items"][0]["source_effect"], "untouched");
    let peek = broker.run(
        &destination,
        "peek",
        &["--limit", "2", "--include-payload"],
        0,
    );
    assert_eq!(peek["count"], 1);
    assert_eq!(
        peek["items"][0]["message_id"],
        sent["items"][0]["destination_id"]
    );
    assert_eq!(peek["items"][0]["payload"]["data"], "AP+A");
    assert_eq!(
        peek["items"][0]["application_properties"][0]["value"],
        json!({"type":"bool","value":true})
    );
    broker.run(
        &source,
        "resend",
        &[
            "--sequence",
            "9223372036854775807",
            "--to-queue",
            &destination,
            "--apply",
        ],
        4,
    );
    broker.expect(&source, (3, 0));
    broker.expect(&destination, (1, 0));

    assert_eq!(
        broker.run(&source, "purge", &["--limit", "1"], 0)["items"][0]["effect"],
        "preview"
    );
    broker.expect(&source, (3, 0));
    let received = broker.run(
        &source,
        "receive",
        &[
            "--mode",
            "receive-and-delete",
            "--limit",
            "1",
            "--include-payload",
            "--apply",
        ],
        6,
    );
    assert_eq!(received["count"], 1);
    assert_eq!(received["items"][0]["source_effect"], "submitted");
    assert_eq!(received["items"][0]["payload"]["data"], "AP+A");
    assert!(received["items"][0].get("lock_token").is_none());
    broker.expect(&source, (2, 0));
    let purged = broker.run(&source, "purge", &["--limit", "1", "--apply"], 6);
    assert_eq!(purged["count"], 1);
    assert_eq!(purged["items"][0]["source_effect"], "submitted");
    assert!(purged["items"][0].get("payload").is_none());
    broker.expect(&source, (1, 0));
}

#[test]
#[ignore = "requires a disposable OS credential store and Floci"]
fn stateless_floci_replay_selection_and_default_drain_are_bounded() {
    let mut broker = LocalBroker::new();
    let selected = broker.queue("select", 3);
    let reasons = broker.queue("reasons", 2);
    let drained = broker.queue("drain", 3);
    let alternate = broker.queue("alternate", 0);
    broker.dead_letters(&selected, 3);
    broker.dead_letters(&reasons, 2);
    broker.dead_letters(&drained, 3);
    let page = broker.run(
        &selected,
        "peek",
        &["--source", "dead-letter", "--limit", "3"],
        0,
    );
    let sequence = page["items"][1]["sequence_number"].as_str().unwrap();
    let route = [
        "--to-queue",
        alternate.as_str(),
        "--mode",
        "copy",
        "--limit",
        "3",
        "--apply",
    ];
    let missing = broker.run(
        &selected,
        "replay",
        &[
            route.as_slice(),
            &["--sequence", sequence, "--sequence", "9223372036854775807"],
        ]
        .concat(),
        4,
    );
    assert_eq!(missing["items"][0]["effect"], "not_sent");
    assert_eq!(missing["items"][1]["effect"], "not_sent");
    broker.expect(&alternate, (0, 0));

    // Floci retains the nonselected PeekLocks until they expire. Use an
    // independent source for matching rather than relying on redelivery.
    let selection = broker.queue("exact", 2);
    broker.dead_letters(&selection, 2);
    let page = broker.run(
        &selection,
        "peek",
        &["--source", "dead-letter", "--limit", "2"],
        0,
    );
    let exact = page["items"][0]["sequence_number"].as_str().unwrap();
    let copied = broker.run(
        &selection,
        "replay",
        &[route.as_slice(), &["--sequence", exact]].concat(),
        0,
    );
    assert_eq!(copied["count"], 1);
    assert_eq!(copied["items"][0]["sequence_number"], exact);
    assert_eq!(copied["items"][0]["source_effect"], "untouched");
    broker.expect(&selection, (0, 2));
    broker.expect(&alternate, (1, 0));
    let copied = broker.run(
        &reasons,
        "replay",
        &[route.as_slice(), &["--reason", "fixture"]].concat(),
        0,
    );
    assert_eq!(copied["count"], 2);
    broker.expect(&reasons, (0, 2));
    broker.expect(&alternate, (3, 0));
    let moved = broker.run(&drained, "resubmit-all", &["--limit", "2", "--apply"], 6);
    assert_eq!(moved["count"], 2);
    assert!(
        moved["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["effect"] == "confirmed" && row["source_effect"] == "submitted")
    );
    broker.expect(&drained, (2, 1));
}
