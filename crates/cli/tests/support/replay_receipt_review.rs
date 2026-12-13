use std::path::Path;

use fe2o3_amqp::types::messaging::{Body, MessageId, Properties};
use fe2o3_amqp::types::primitives::Value as Amqp;
use serde_json::Value;
use tokio::sync::oneshot;

use super::peek_peer::NS;
use super::publish_peer::{Fault, QUEUE, observed_transfers};
use super::replay_wire::{
    DESTINATION, FIRST, Peer, check_requests, offer_deliveries, source_message,
};
use super::stateless_wire::answer_peek;
use super::wire_link::WireLink;
use super::{AppConfig, Fixture, ProfileEnvironment, serve_http, value};

const QUEUE_NAME: &str = "orders";
const DEAD_LETTER: &str = "orders/$DeadLetterQueue";

#[test]
#[ignore = "requires a disposable native credential store; no Floci or live service"]
fn loopback_review_ambiguous_move_receipt_with_read_only_peeks() {
    let source = Peer::bind();
    let destination = Peer::bind();
    let mut fixture = Fixture::new_in_environment(&source.secret(), Some(ProfileEnvironment::Prod));
    fixture.add_peer_in_environment(
        DESTINATION,
        &destination.secret(),
        Some(ProfileEnvironment::Prod),
    );
    let destination_id = AppConfig::load_from(&fixture.dir.path().join("config.toml"))
        .unwrap()
        .profiles
        .into_iter()
        .find(|profile| profile.name == DESTINATION)
        .unwrap()
        .id;

    let (move_result, first_destination_id) =
        leave_second_publish_unconfirmed(&fixture, &source, &destination);
    let path = fixture.dir.path().join("move-receipt.json");
    std::fs::write(&path, &move_result).unwrap();
    let archived = parse_receipt(&path);
    let row = &archived["items"][1];
    assert_eq!(row["effect"], "unknown");
    assert_eq!(row["source_effect"], "untouched");
    assert_eq!(row["source"]["profile_id"], fixture.profile.id.to_string());
    assert_eq!(row["destination"]["profile_id"], destination_id.to_string());
    assert_ne!(
        row["source"]["profile_id"],
        row["destination"]["profile_id"]
    );
    assert_eq!(row["source"]["entity"]["queue"], QUEUE_NAME);
    assert_eq!(row["destination"]["entity"]["queue"], QUEUE_NAME);
    let original_sequence = row["sequence_number"].as_str().unwrap();
    let assigned_id = row["destination_id"].as_str().unwrap();
    assert_eq!(original_sequence, (FIRST + 1).to_string());
    assert_eq!(row["source_sub_queue"], "dead-letter");

    let original = bounded_peek(
        &fixture,
        &source,
        &row["source"],
        row["source_sub_queue"].as_str().unwrap(),
        Some(original_sequence),
        MessageId::String("origin-1".into()),
    );
    assert_eq!(original["items"][0]["sequence_number"], original_sequence);
    assert_eq!(original["items"][0]["message_id"], "origin-1");

    let destination_page = bounded_peek(
        &fixture,
        &destination,
        &row["destination"],
        "main",
        None,
        MessageId::String(first_destination_id.clone()),
    );
    assert_eq!(
        destination_page["items"][0]["message_id"],
        first_destination_id
    );
    let matched = destination_page["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["message_id"] == assigned_id);
    assert_eq!(
        matched, None,
        "the bounded page must miss the uncertain publication"
    );
    // The peek miss is an observation, not a replacement for the saved effect.
    assert_eq!(std::fs::read(&path).unwrap(), move_result);
    assert_eq!(parse_receipt(&path)["items"][1]["effect"], "unknown");
    source.assert_no_connections();
    destination.assert_no_connections();
}

fn parse_receipt(path: &Path) -> Value {
    let receipt: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(receipt["schema_version"], 1);
    assert_eq!(receipt["command"], "message.replay");
    assert_eq!(receipt["status"], "error");
    assert_eq!(receipt["error"]["kind"], "partial_or_unknown");
    assert_eq!(receipt["count"], 2);
    receipt
}

fn leave_second_publish_unconfirmed(
    fixture: &Fixture,
    source: &Peer,
    destination: &Peer,
) -> (Vec<u8>, String) {
    let source_http = serve_http(
        source.http.try_clone().unwrap(),
        [Some(("200 OK", NS)), Some(("200 OK", QUEUE))],
        None,
    );
    let dest_http = serve_http(
        destination.http.try_clone().unwrap(),
        [
            Some(("200 OK", NS)),
            Some(("200 OK", QUEUE)),
            Some(("200 OK", QUEUE)),
        ],
        None,
    );
    let (exited, done) = oneshot::channel();
    let original = source.spawn(async move |socket| {
        let mut connection = WireLink::accept(&socket).await;
        offer_deliveries(connection.accept_reader(DEAD_LETTER).await, 2, false, done).await
    });
    let publish =
        destination.spawn(async move |socket| observed_transfers(&socket, Fault::LostAck).await);
    let output = fixture
        .command(&[
            "message",
            "replay",
            "--queue",
            QUEUE_NAME,
            "--to-queue",
            QUEUE_NAME,
            "--destination-profile",
            DESTINATION,
            "--mode",
            "move",
            "--limit",
            "2",
            "--apply",
            "--confirm-source",
            QUEUE_NAME,
            "--confirm-destination",
            QUEUE_NAME,
            "--timeout-ms",
            "10000",
            "--output",
            "json",
        ])
        .output()
        .unwrap();
    exited.send(()).unwrap();
    let receipt = value(&output, 6);
    assert_eq!(receipt["items"][0]["effect"], "confirmed");
    assert_eq!(receipt["items"][0]["source_effect"], "submitted");
    let observed = publish.join().unwrap();
    assert_eq!(original.join().unwrap(), [FIRST]);
    for (transfer, item) in observed.iter().zip(receipt["items"].as_array().unwrap()) {
        assert_eq!(
            transfer,
            &Some(MessageId::String(
                item["destination_id"].as_str().unwrap().into()
            ))
        );
    }
    assert_eq!(observed.len(), 2);
    check_requests(&source_http, &["/$namespaceinfo", "/orders"]);
    check_requests(&dest_http, &["/$namespaceinfo", "/orders", "/orders"]);
    source.assert_no_connections();
    destination.assert_no_connections();
    (
        output.stdout,
        receipt["items"][0]["destination_id"]
            .as_str()
            .unwrap()
            .to_owned(),
    )
}

fn bounded_peek(
    fixture: &Fixture,
    peer: &Peer,
    endpoint: &Value,
    subqueue: &str,
    from: Option<&str>,
    returned_id: MessageId,
) -> Value {
    let http = serve_http(peer.http.try_clone().unwrap(), [Some(("200 OK", NS))], None);
    let (exited, done) = oneshot::channel();
    let start = from.map_or(0, |sequence| sequence.parse().unwrap());
    let path = if subqueue == "dead-letter" {
        DEAD_LETTER
    } else {
        QUEUE_NAME
    };
    let task = peer.spawn(async move |socket| {
        answer_read_only_peek(socket, path, start, returned_id, done).await;
    });

    let entity = &endpoint["entity"];
    assert_eq!(entity["kind"], "queue");
    // Use only the saved receipt's route, with a distinct profile UUID on
    // each read even though the queue names are identical.
    let mut command = super::executable::command();
    command
        .env("SIFT_CONFIG_DIR", fixture.dir.path())
        .env("NO_PROXY", "127.0.0.1,localhost")
        .stdin(std::process::Stdio::null())
        .args([
            "message",
            "peek",
            "--profile",
            endpoint["profile_id"].as_str().unwrap(),
            "--queue",
            entity["queue"].as_str().unwrap(),
            "--source",
            subqueue,
            "--limit",
            "1",
            "--timeout-ms",
            "8000",
            "--output",
            "json",
        ]);
    if let Some(sequence) = from {
        command.args(["--from-sequence", sequence]);
    }
    let output = command.output().unwrap();
    let _ = exited.send(());
    let observation = value(&output, 0);
    assert_eq!(observation["schema_version"], 1);
    assert_eq!(observation["command"], "message.peek");
    assert_eq!(observation["count"], 1);
    assert_eq!(observation["items"][0]["entity"], *entity);
    assert_eq!(observation["items"][0]["source"], subqueue);
    check_requests(&http, &["/$namespaceinfo"]);
    task.join().unwrap();
    peer.assert_no_connections();
    observation
}

async fn answer_read_only_peek(
    listener: tokio::net::TcpListener,
    path: &str,
    start: i64,
    returned_id: MessageId,
    exited: oneshot::Receiver<()>,
) {
    let mut connection = WireLink::accept(&listener).await;
    let mut link = connection.accept_reader(path).await;
    let mut row = source_message(u8::from(path == DEAD_LETTER));
    row.properties = Some(Properties::builder().message_id(returned_id).build());
    answer_peek(&mut link, start, row).await;
    // The only delivery was the management response; the read link never
    // offered a lock or a delivery that could be completed.
    tokio::select! {
        biased;
        result = link.requests.recv::<Body<Amqp>>() => assert!(result.is_err(), "receipt review sent an extra management operation"),
        attached = connection.next_attach() => assert!(!attached, "receipt review tried to open another AMQP link"),
        result = exited => result.unwrap(),
    }
}
