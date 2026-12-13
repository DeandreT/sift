use std::net::TcpListener;
use std::time::Duration;

use fe2o3_amqp::Sender;
use fe2o3_amqp::link::delivery::Sendable;
use fe2o3_amqp::types::messaging::{
    ApplicationProperties, Body, Data, DeliveryAnnotations, Message, MessageAnnotations, MessageId,
    Outcome, Properties,
};
use fe2o3_amqp::types::primitives::Value as Amqp;
use serde_json::Value;
use sift_core::config::ProfileEnvironment;
use time::OffsetDateTime;
use tokio::sync::oneshot;

use super::peek_peer::NS;
use super::publish_peer::{Fault, QUEUE, observed_transfers};
use super::wire_link::{EntityLink, WireLink};
use super::{Fixture, SECRET, WAIT, serve_http, value};

pub(super) const SOURCE: &str = "dead-orders";
pub(super) const DLQ: &str = "dead-orders/$DeadLetterQueue";
pub(super) const DESTINATION: &str = "Recovery";
pub(super) const FIRST: i64 = 9_007_199_254_740_993;
pub(super) const SOURCE_QUEUE: &str = r#"<entry xmlns="http://www.w3.org/2005/Atom"><title>dead-orders</title>
<content type="application/xml"><QueueDescription xmlns="http://schemas.microsoft.com/netservices/2010/10/servicebus/connect">
<Status>Active</Status></QueueDescription></content></entry>"#;

pub(super) struct Peer {
    pub(super) http: TcpListener,
    amqp: TcpListener,
}

impl Peer {
    pub(super) fn bind() -> Self {
        Self {
            http: TcpListener::bind("127.0.0.1:0").unwrap(),
            amqp: TcpListener::bind("127.0.0.1:0").unwrap(),
        }
    }

    pub(super) fn secret(&self) -> String {
        let amqp = self.amqp.local_addr().unwrap();
        let http = self.http.local_addr().unwrap();
        format!(
            "Endpoint=sb://{amqp};SharedAccessKeyName=dev;SharedAccessKey={SECRET};\
             UseDevelopmentEmulator=true;ManagementEndpoint=http://{http}/"
        )
    }

    pub(super) fn assert_no_connections(&self) {
        for listener in [&self.http, &self.amqp] {
            listener.set_nonblocking(true).unwrap();
            assert_eq!(
                listener.accept().unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
            listener.set_nonblocking(false).unwrap();
        }
    }

    pub(super) fn spawn<T: Send + 'static>(
        &self,
        run: impl AsyncFnOnce(tokio::net::TcpListener) -> T + Send + 'static,
    ) -> std::thread::JoinHandle<T> {
        let socket = self.amqp.try_clone().unwrap();
        socket.set_nonblocking(true).unwrap();
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    let socket = tokio::net::TcpListener::from_std(socket).unwrap();
                    tokio::time::timeout(WAIT, run(socket)).await.unwrap()
                })
        })
    }
}

async fn source_peer(
    listener: tokio::net::TcpListener,
    count: u8,
    subprocess_exited: oneshot::Receiver<()>,
) -> Vec<i64> {
    let mut connection = WireLink::accept(&listener).await;
    let source = connection.accept_reader(DLQ).await;
    offer_deliveries(source, count, false, subprocess_exited).await
}

pub(super) fn source_message(index: u8) -> Message<Data> {
    let held_until = OffsetDateTime::now_utc() + time::Duration::minutes(2);
    let reason = if index == 1 { "skipped" } else { "fixture" };
    Message::builder()
        .properties(
            Properties::builder()
                .message_id(format!("origin-{index}"))
                .build(),
        )
        .application_properties(
            ApplicationProperties::builder()
                .insert("DeadLetterReason", reason)
                .insert("flag", true)
                .build(),
        )
        .delivery_annotations(
            DeliveryAnnotations::builder()
                .insert("x-opt-lock-token", Amqp::Uuid([index + 1; 16].into()))
                .build(),
        )
        .message_annotations(
            MessageAnnotations::builder()
                .insert(
                    "x-opt-sequence-number",
                    Amqp::Long(FIRST + i64::from(index)),
                )
                .insert("x-opt-locked-until", Amqp::Timestamp(held_until.into()))
                .build(),
        )
        .data(vec![index, 0, 255])
        .build()
}

pub(super) async fn offer_deliveries(
    mut source: EntityLink<Sender>,
    count: u8,
    offer_extra: bool,
    mut subprocess_exited: oneshot::Receiver<()>,
) -> Vec<i64> {
    let mut settlements = tokio::task::JoinSet::new();
    for index in 0..count {
        let sequence = FIRST + i64::from(index);
        let sent = source
            .deliveries
            .send_batchable(
                Sendable::builder()
                    .message(source_message(index))
                    .settled(false)
                    .build(),
            )
            .await
            .unwrap();
        settlements.spawn(async move { (sequence, sent.await) });
    }

    // Keep the owning link up until the actual CLI process exits. Count peer-side
    // Accepted dispositions, and fail if it tries to settle through management.
    let extra = async {
        if offer_extra {
            let result = source
                .deliveries
                .send_batchable(
                    Sendable::builder()
                        .message(source_message(count))
                        .settled(false)
                        .build(),
                )
                .await;
            assert!(
                result.is_err(),
                "CLI requested credit above the explicit limit"
            );
        }
        std::future::pending::<()>().await;
    };
    tokio::select! {
        biased;
        result = source.requests.recv::<Body<Amqp>>() => {
            assert!(result.is_err(), "unexpected source management operation during settlement");
            subprocess_exited.await.unwrap();
        }
        () = extra => unreachable!(),
        result = &mut subprocess_exited => result.unwrap(),
    }
    let mut completed = Vec::new();
    while let Ok(Some(result)) =
        tokio::time::timeout(Duration::from_secs(1), settlements.join_next()).await
    {
        if let (sequence, Ok(Outcome::Accepted(_))) = result.unwrap() {
            completed.push(sequence);
        }
    }
    completed.sort_unstable();
    completed
}

#[test]
#[ignore = "requires a disposable native credential store; no emulator or live service"]
fn loopback_replay_move_only_completes_the_confirmed_source_delivery() {
    check_move(Fault::LostAck, "3", 6);
    check_move(Fault::Refused, "1", 4);
}

fn check_move(fault: Fault, limit: &str, exit: i32) {
    let source = Peer::bind();
    let target = Peer::bind();
    let mut fixture = Fixture::new_in_environment(&source.secret(), Some(ProfileEnvironment::Prod));
    fixture.add_peer_in_environment(
        DESTINATION,
        &target.secret(),
        Some(ProfileEnvironment::Prod),
    );
    let args = [
        "message",
        "replay",
        "--queue",
        SOURCE,
        "--to-queue",
        "orders",
        "--destination-profile",
        DESTINATION,
        "--mode",
        "move",
        "--limit",
        limit,
    ];
    assert_eq!(
        value(&fixture.command(&args).output().unwrap(), 0)["items"][0]["effect"],
        "preview"
    );
    for confirmation in [
        ["--confirm-source", SOURCE],
        ["--confirm-destination", "orders"],
    ] {
        let denied = fixture
            .command(&[args.as_slice(), &["--apply"], &confirmation].concat())
            .output()
            .unwrap();
        assert_eq!(value(&denied, 3)["error"]["kind"], "authorization");
    }
    source.assert_no_connections();
    target.assert_no_connections();

    let source_http = serve_http(
        source.http.try_clone().unwrap(),
        [Some(("200 OK", NS)), Some(("200 OK", SOURCE_QUEUE))],
        None,
    );
    let target_http = serve_http(
        target.http.try_clone().unwrap(),
        [
            Some(("200 OK", NS)),
            Some(("200 OK", QUEUE)),
            Some(("200 OK", QUEUE)),
        ],
        None,
    );
    let (done, exited) = oneshot::channel();
    let count = limit.parse().unwrap();
    let origin = source.spawn(async move |socket| source_peer(socket, count, exited).await);
    let destination = target.spawn(async move |socket| observed_transfers(&socket, fault).await);
    let output = fixture
        .command(
            &[
                args.as_slice(),
                &[
                    "--apply",
                    "--confirm-source",
                    SOURCE,
                    "--confirm-destination",
                    "orders",
                    "--timeout-ms",
                    "10000",
                ],
            ]
            .concat(),
        )
        .output()
        .unwrap();
    done.send(()).unwrap();
    let effects = value(&output, exit);
    let observed = destination.join().unwrap();
    let completed = origin.join().unwrap();
    let source_requests = ["/$namespaceinfo", "/dead-orders"];
    let destination_requests = ["/$namespaceinfo", "/orders", "/orders"];
    check_requests(&source_http, &source_requests);
    check_requests(&target_http, &destination_requests);
    source.assert_no_connections();
    target.assert_no_connections();
    check_receipts(fault, &effects, &observed, &completed);
}

pub(super) fn check_requests(seen: &std::sync::mpsc::Receiver<String>, paths: &[&str]) {
    for path in paths {
        let request = seen.recv_timeout(WAIT).unwrap();
        assert!(
            request.starts_with(&format!("GET {path}?")),
            "unexpected management route"
        );
    }
}

fn check_receipts(
    fault: Fault,
    effects: &Value,
    observed: &[Option<MessageId>],
    completed: &[i64],
) {
    let receipt = effects["items"].as_array().unwrap();
    let (states, expected_completed): (&[(&str, &str)], &[i64]) = match fault {
        Fault::LostAck => (
            &[
                ("confirmed", "submitted"),
                ("unknown", "untouched"),
                ("not_sent", "untouched"),
            ],
            &[FIRST],
        ),
        Fault::Refused => (&[("not_sent", "untouched")], &[]),
        _ => unreachable!(),
    };
    assert_eq!(receipt.len(), states.len());
    assert_eq!(
        observed.len(),
        if matches!(fault, Fault::LostAck) {
            2
        } else {
            1
        }
    );
    assert_eq!(completed, expected_completed);
    for (index, (row, (publish, source))) in receipt.iter().zip(states).enumerate() {
        assert_eq!(
            row["sequence_number"],
            (FIRST + i64::try_from(index).unwrap()).to_string()
        );
        assert_eq!(row["effect"], *publish);
        assert_eq!(row["source_effect"], *source);
        if let Some(peer_id) = observed.get(index) {
            let id = row["destination_id"].as_str().unwrap();
            assert_eq!(peer_id, &Some(MessageId::String(id.into())));
        } else {
            assert!(row["destination_id"].is_null());
        }
    }
}
