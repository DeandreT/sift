use std::time::Duration;

use fe2o3_amqp::types::messaging::{
    ApplicationProperties, Body, Data, Message, MessageId, Properties,
    message::__private::Serializable,
};
use fe2o3_amqp::types::primitives::{Binary, OrderedMap, SimpleValue, Value as Amqp};
use fe2o3_amqp::{Receiver, Sender};
use serde_json::Value;
use tokio::sync::oneshot;

use super::peek_peer::NS;
use super::publish_peer::QUEUE;
use super::replay_wire::{
    DESTINATION, DLQ, FIRST, Peer, SOURCE, SOURCE_QUEUE, check_requests, offer_deliveries,
    source_message,
};
use super::wire_link::{EntityLink, WireLink};
use super::{Fixture, serve_http, value};

fn run(fixture: &Fixture, args: &[&str], exit: i32) -> Value {
    let command = [&["message", "--timeout-ms", "12000"][..], args].concat();
    value(&fixture.command(&command).output().unwrap(), exit)
}

fn receipt_ids(receipt: &Value) -> Vec<MessageId> {
    receipt["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| MessageId::String(row["destination_id"].as_str().unwrap().into()))
        .collect()
}

async fn accept_publications(receiver: &mut Receiver, expected: &[u8]) -> Vec<MessageId> {
    let mut ids = Vec::new();
    for index in expected {
        let transfer = receiver.recv::<Body<Amqp>>().await.unwrap();
        let Body::Data(data) = transfer.body() else {
            panic!("expected binary data")
        };
        assert_eq!(data.len(), 1);
        assert_eq!(data[0].0.as_ref(), &[*index, 0, 255]);
        let properties = transfer.message().application_properties.as_ref().unwrap();
        assert_eq!(properties.get("flag"), Some(&SimpleValue::Bool(true)));
        assert!(properties.get("DeadLetterReason").is_none());
        let id = transfer
            .message()
            .properties
            .as_ref()
            .unwrap()
            .message_id
            .clone()
            .unwrap();
        assert_ne!(id, MessageId::String(format!("origin-{index}")));
        assert!(!ids.contains(&id), "a delivery was published twice");
        ids.push(id);
        receiver.accept(&transfer).await.unwrap();
    }
    assert!(
        !matches!(
            tokio::time::timeout(Duration::from_secs(2), receiver.recv::<Body<Amqp>>()).await,
            Ok(Ok(_))
        ),
        "the destination received more transfers than expected"
    );
    ids
}

pub(super) async fn answer_peek(
    source: &mut EntityLink<Sender>,
    requested: i64,
    mut row: Message<Data>,
) {
    let request = source
        .requests
        .recv::<OrderedMap<String, Amqp>>()
        .await
        .unwrap();
    let properties = request.message().application_properties.as_ref().unwrap();
    assert_eq!(
        properties.get("operation"),
        Some(&SimpleValue::from("com.microsoft:peek-message"))
    );
    assert_eq!(
        request.body().get("from-sequence-number"),
        Some(&Amqp::Long(requested))
    );
    assert_eq!(request.body().get("message-count"), Some(&Amqp::Int(1)));
    let correlation = request
        .message()
        .properties
        .as_ref()
        .unwrap()
        .message_id
        .clone()
        .unwrap();
    source.requests.accept(&request).await.unwrap();
    row.delivery_annotations = None;
    let encoded = serde_amqp::to_vec(&Serializable(row)).unwrap();
    let entries = vec![OrderedMap::from_iter([(
        "message".to_owned(),
        Binary::from(encoded),
    )])];
    source
        .replies
        .send(
            Message::builder()
                .properties(Properties::builder().correlation_id(correlation).build())
                .application_properties(
                    ApplicationProperties::builder()
                        .insert("status-code", 200_u16)
                        .build(),
                )
                .value(OrderedMap::from_iter([("messages".to_owned(), entries)]))
                .build(),
        )
        .await
        .unwrap();
}

#[test]
#[ignore = "requires a disposable native credential store; no Floci or live service"]
fn loopback_stateless_resend_uses_only_the_exact_peeked_row() {
    for found in [true, false] {
        let peer = Peer::bind();
        let fixture = Fixture::new(&peer.secret());
        let exact = (FIRST + 1).to_string();
        let args = [
            "resend",
            "--queue",
            SOURCE,
            "--sequence",
            &exact,
            "--to-queue",
            "orders",
        ];
        assert_eq!(run(&fixture, &args, 0)["items"][0]["effect"], "preview");
        peer.assert_no_connections();
        let http = serve_http(
            peer.http.try_clone().unwrap(),
            [
                Some(("200 OK", NS)),
                Some(("200 OK", SOURCE_QUEUE)),
                Some(("200 OK", QUEUE)),
            ],
            None,
        );
        let (exited, done) = oneshot::channel();
        let amqp = peer.spawn(async move |socket| {
            let mut wire = WireLink::accept(&socket).await;
            let mut target = wire.accept_publisher("orders").await;
            let mut source = wire.accept_reader(SOURCE).await;
            // A bounded peek may return the next row; it is not a match.
            answer_peek(&mut source, FIRST + 1, source_message(if found { 1 } else { 2 })).await;
            let expected: &[u8] = if found { &[1] } else { &[] };
            let (ids, ()) = tokio::join!(
                accept_publications(&mut target.deliveries, expected),
                async {
                    tokio::select! {
                        biased;
                        result = source.requests.recv::<Body<Amqp>>() => assert!(result.is_err(), "resend tried to mutate its source"),
                        result = done => result.unwrap(),
                    }
                },
            );
            ids
        });
        let result = run(
            &fixture,
            &[args.as_slice(), &["--apply"]].concat(),
            if found { 0 } else { 4 },
        );
        let _ = exited.send(());
        let item = &result["items"][0];
        assert_eq!(item["sequence_number"], exact);
        assert_eq!(item["source_effect"], "untouched");
        let received = amqp.join().unwrap();
        if found {
            assert_eq!(item["effect"], "confirmed");
            assert_eq!(receipt_ids(&result), received);
        } else {
            assert_eq!(item["effect"], "not_sent");
            assert!(item["destination_id"].is_null());
            assert_eq!(received, [] as [MessageId; 0]);
        }
        check_requests(&http, &["/$namespaceinfo", "/dead-orders", "/orders"]);
        peer.assert_no_connections();
    }
}

#[test]
#[ignore = "requires a disposable native credential store; no Floci or live service"]
fn loopback_stateless_receive_delete_and_purge_respect_the_limit() {
    for (operation, limit, flags) in [
        (
            "receive",
            2_u8,
            &["--mode", "receive-and-delete", "--include-payload"][..],
        ),
        ("purge", 1_u8, &[][..]),
    ] {
        let peer = Peer::bind();
        let fixture = Fixture::new(&peer.secret());
        let limit_arg = limit.to_string();
        let args = [
            &[operation, "--queue", SOURCE, "--limit", &limit_arg][..],
            flags,
        ]
        .concat();
        assert_eq!(run(&fixture, &args, 0)["items"][0]["effect"], "preview");
        peer.assert_no_connections();
        let http = serve_http(
            peer.http.try_clone().unwrap(),
            [Some(("200 OK", NS)), Some(("200 OK", SOURCE_QUEUE))],
            None,
        );
        let (exited, done) = oneshot::channel();
        let amqp = peer.spawn(async move |socket| {
            let mut wire = WireLink::accept(&socket).await;
            offer_deliveries(wire.accept_reader(SOURCE).await, limit, true, done).await
        });
        let result = run(&fixture, &[args.as_slice(), &["--apply"]].concat(), 6);
        exited.send(()).unwrap();
        let expected: Vec<i64> = (0..limit).map(|index| FIRST + i64::from(index)).collect();
        assert_eq!(amqp.join().unwrap(), expected);
        let rows = result["items"].as_array().unwrap();
        assert_eq!(rows.len(), usize::from(limit));
        for (index, (row, sequence)) in rows.iter().zip(expected).enumerate() {
            assert_eq!(row["sequence_number"], sequence.to_string());
            assert_eq!(row["source_effect"], "submitted");
            assert_eq!(row["effect"], "unknown");
            assert!(row.get("lock_token").is_none());
            if operation == "receive" {
                assert_eq!(row["payload"]["data"], ["AAD/", "AQD/"][index]);
            } else {
                assert!(row.get("payload").is_none());
            }
        }
        check_requests(&http, &["/$namespaceinfo", "/dead-orders"]);
        peer.assert_no_connections();
    }
}

#[test]
#[ignore = "requires a disposable native credential store; no Floci or live service"]
fn loopback_stateless_replay_selects_rows_and_bounds_default_resubmit() {
    let exact = (FIRST + 1).to_string();
    check_selected(["--sequence", &exact], &[1]);
    check_selected(["--reason", "fixture"], &[0, 2]);
    check_default_resubmit();
}

fn check_selected(selection: [&str; 2], expected: &'static [u8]) {
    let source = Peer::bind();
    let destination = Peer::bind();
    let mut fixture = Fixture::new(&source.secret());
    fixture.add_peer(DESTINATION, &destination.secret());
    let args = [
        "replay",
        "--queue",
        SOURCE,
        "--destination-profile",
        DESTINATION,
        "--to-queue",
        "orders",
        "--mode",
        "copy",
        "--limit",
        "3",
        selection[0],
        selection[1],
    ];
    assert_eq!(run(&fixture, &args, 0)["items"][0]["effect"], "preview");
    source.assert_no_connections();
    destination.assert_no_connections();
    let source_http = serve_http(
        source.http.try_clone().unwrap(),
        [Some(("200 OK", NS)), Some(("200 OK", SOURCE_QUEUE))],
        None,
    );
    let target_http = serve_http(
        destination.http.try_clone().unwrap(),
        [
            Some(("200 OK", NS)),
            Some(("200 OK", QUEUE)),
            Some(("200 OK", QUEUE)),
        ],
        None,
    );
    let (exited, done) = oneshot::channel();
    let origin = source.spawn(async move |socket| {
        let mut wire = WireLink::accept(&socket).await;
        offer_deliveries(wire.accept_reader(DLQ).await, 3, true, done).await
    });
    let target = destination.spawn(async move |socket| {
        let mut wire = WireLink::accept(&socket).await;
        let mut target = wire.accept_publisher("orders").await;
        accept_publications(&mut target.deliveries, expected).await
    });
    let receipt = run(&fixture, &[args.as_slice(), &["--apply"]].concat(), 0);
    exited.send(()).unwrap();
    assert_eq!(origin.join().unwrap(), [] as [i64; 0]);
    check_replay_rows(&receipt, expected, "untouched", &target.join().unwrap());
    check_requests(&source_http, &["/$namespaceinfo", "/dead-orders"]);
    check_requests(&target_http, &["/$namespaceinfo", "/orders", "/orders"]);
    source.assert_no_connections();
    destination.assert_no_connections();
}

fn check_default_resubmit() {
    let peer = Peer::bind();
    let fixture = Fixture::new(&peer.secret());
    let args = ["resubmit-all", "--queue", SOURCE, "--limit", "2"];
    assert_eq!(run(&fixture, &args, 0)["items"][0]["effect"], "preview");
    peer.assert_no_connections();
    let http = serve_http(
        peer.http.try_clone().unwrap(),
        [
            Some(("200 OK", NS)),
            Some(("200 OK", SOURCE_QUEUE)),
            Some(("200 OK", SOURCE_QUEUE)),
            Some(("200 OK", SOURCE_QUEUE)),
        ],
        None,
    );
    let (exited, done) = oneshot::channel();
    let amqp = peer.spawn(async move |socket| {
        // The routed drain opens its publisher first, then a distinct
        // PeekLock receiver on the same authenticated namespace.
        let mut writer = WireLink::accept(&socket).await;
        let mut destination = writer.accept_publisher(SOURCE).await;
        let mut reader = WireLink::accept(&socket).await;
        let source = reader.accept_reader(DLQ).await;
        tokio::join!(
            accept_publications(&mut destination.deliveries, &[0, 1]),
            offer_deliveries(source, 2, true, done),
        )
    });
    let receipt = run(&fixture, &[args.as_slice(), &["--apply"]].concat(), 6);
    exited.send(()).unwrap();
    let (observed, completed) = amqp.join().unwrap();
    assert_eq!(completed, [FIRST, FIRST + 1]);
    check_replay_rows(&receipt, &[0, 1], "submitted", &observed);
    check_requests(
        &http,
        &[
            "/$namespaceinfo",
            "/dead-orders",
            "/dead-orders",
            "/dead-orders",
        ],
    );
    peer.assert_no_connections();
}

fn check_replay_rows(
    receipt: &Value,
    expected: &[u8],
    source_effect: &str,
    observed: &[MessageId],
) {
    let rows = receipt["items"].as_array().unwrap();
    assert_eq!(rows.len(), expected.len());
    assert_eq!(receipt_ids(receipt), observed);
    for (row, index) in rows.iter().zip(expected) {
        assert_eq!(
            row["sequence_number"],
            (FIRST + i64::from(*index)).to_string()
        );
        assert_eq!(row["effect"], "confirmed");
        assert_eq!(row["source_effect"], source_effect);
    }
}
