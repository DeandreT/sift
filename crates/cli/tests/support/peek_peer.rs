use std::net::SocketAddr;
use std::process::{Command, Output};

use fe2o3_amqp::acceptor::{
    ConnectionAcceptor, LinkAcceptor, LinkEndpoint, ListenerSessionHandle, SaslAnonymousMechanism,
    SessionAcceptor,
};
use fe2o3_amqp::link::DetachError;
use fe2o3_amqp::types::messaging::{
    ApplicationProperties, Message, MessageAnnotations, Properties, TargetArchetype,
    message::__private::Serializable,
};
use fe2o3_amqp::types::primitives::{Binary, OrderedMap, SimpleValue, Value};
use fe2o3_amqp::{Receiver, Sender};
use tokio::net::TcpListener;

use super::{Fixture, SECRET, WAIT, http_fixture, value};

const NS: &str = r#"<entry xmlns="http://www.w3.org/2005/Atom"><title>fixture</title>
<content type="application/xml"><NamespaceInfo xmlns="http://schemas.microsoft.com/netservices/2010/10/servicebus/connect">
<Name>fixture</Name></NamespaceInfo></content></entry>"#;
const TRANSFER: &str = "events/Subscriptions/fulfillment/$Transfer/$DeadLetterQueue";
const START: i64 = 9_007_199_254_740_993;

#[derive(Clone, Copy)]
enum Page {
    Multipart,
    Oversized,
    Denied,
    CancelOnDetach,
}

async fn requests(session: &mut ListenerSessionHandle, path: &str) -> Receiver {
    let attach = session.next_incoming_attach().await.unwrap();
    let Some(TargetArchetype::Target(target)) = attach.target.as_deref() else {
        panic!("AMQP management requires an ordinary target");
    };
    assert_eq!(target.address.as_deref(), Some(path));
    let LinkEndpoint::Receiver(receiver) = LinkAcceptor::new()
        .accept_incoming_attach(attach, session)
        .await
        .unwrap()
    else {
        panic!("expected the request link");
    };
    receiver
}

async fn replies(session: &mut ListenerSessionHandle, path: &str) -> Sender {
    let attach = session.next_incoming_attach().await.unwrap();
    assert_eq!(
        attach
            .source
            .as_ref()
            .and_then(|source| source.address.as_deref()),
        Some(path)
    );
    let LinkEndpoint::Sender(sender) = LinkAcceptor::new()
        .accept_incoming_attach(attach, session)
        .await
        .unwrap()
    else {
        panic!("expected the reply link");
    };
    sender
}

async fn authorize(requests: &mut Receiver, replies: &mut Sender, resource: &str) {
    let request = requests.recv::<String>().await.unwrap();
    let props = request.message().application_properties.as_ref().unwrap();
    assert_eq!(
        props.get("operation"),
        Some(&SimpleValue::from("put-token"))
    );
    assert_eq!(props.get("name"), Some(&SimpleValue::from(resource)));
    let id = request
        .message()
        .properties
        .as_ref()
        .unwrap()
        .message_id
        .clone()
        .unwrap();
    requests.accept(&request).await.unwrap();
    replies
        .send(
            Message::builder()
                .properties(Properties::builder().correlation_id(id).build())
                .application_properties(
                    ApplicationProperties::builder()
                        .insert("status-code", 202_u16)
                        .build(),
                )
                .value(Value::Null)
                .build(),
        )
        .await
        .unwrap();
}

async fn peer(
    listener: TcpListener,
    address: SocketAddr,
    finished: tokio::sync::oneshot::Receiver<()>,
    page: Page,
    child_id: u32,
) {
    let (stream, _) = listener.accept().await.unwrap();
    let mut conn = ConnectionAcceptor::builder()
        .container_id("sift-cli-transfer-fixture")
        .sasl_acceptor(SaslAnonymousMechanism::new())
        .build()
        .accept(stream)
        .await
        .unwrap();
    let mut session = SessionAcceptor::new().accept(&mut conn).await.unwrap();
    let mut cbs_requests = requests(&mut session, "$cbs").await;
    let mut cbs_replies = replies(&mut session, "$cbs").await;
    let entity = format!("amqp://{address}/{TRANSFER}");
    authorize(&mut cbs_requests, &mut cbs_replies, &entity).await;
    let mut peek_link = replies(&mut session, &entity).await;
    authorize(
        &mut cbs_requests,
        &mut cbs_replies,
        &format!("{entity}/$management"),
    )
    .await;
    let mgmt_path = format!("{TRANSFER}/$management");
    let mut request_link = requests(&mut session, &mgmt_path).await;
    let mut reply_link = replies(&mut session, &mgmt_path).await;
    let request = request_link
        .recv::<OrderedMap<String, Value>>()
        .await
        .unwrap();
    assert_eq!(
        request.body().get("from-sequence-number"),
        Some(&Value::Long(START))
    );
    assert_eq!(request.body().get("message-count"), Some(&Value::Int(1)));
    let id = request
        .message()
        .properties
        .as_ref()
        .unwrap()
        .message_id
        .clone()
        .unwrap();
    request_link.accept(&request).await.unwrap();

    let reply = Message::builder().properties(Properties::builder().correlation_id(id).build());
    if matches!(page, Page::Denied) {
        reply_link
            .send(
                reply
                    .application_properties(
                        ApplicationProperties::builder()
                            .insert("status-code", 403_u16)
                            .build(),
                    )
                    .value(Value::Null)
                    .build(),
            )
            .await
            .unwrap();
        let _ = finished.await;
        return;
    }
    let rows = vec![OrderedMap::from_iter([(
        "message".to_owned(),
        encoded_message(page),
    )])];
    reply_link
        .send(
            reply
                .application_properties(
                    ApplicationProperties::builder()
                        .insert("status-code", 200_u16)
                        .build(),
                )
                .value(OrderedMap::from_iter([("messages".to_owned(), rows)]))
                .build(),
        )
        .await
        .unwrap();
    if matches!(page, Page::CancelOnDetach) {
        assert!(matches!(
            peek_link.on_detach().await,
            DetachError::ClosedByRemote | DetachError::DetachedByRemote
        ));
        assert!(
            Command::new("kill")
                .args(["-TERM", &child_id.to_string()])
                .status()
                .unwrap()
                .success()
        );
    }
    let _ = finished.await;
}

fn encoded_message(page: Page) -> Binary {
    let tail = match page {
        Page::Oversized => vec![0x80; 16 * 1024 * 1024],
        _ => vec![0x80],
    };
    let message = Message::builder()
        .properties(
            Properties::builder()
                .message_id(42_u64)
                .correlation_id("42".to_owned())
                .build(),
        )
        .message_annotations(
            MessageAnnotations::builder()
                .insert("x-opt-sequence-number", i64::MAX)
                .insert("x-opt-enqueue-sequence-number", START)
                .build(),
        )
        .application_properties(
            ApplicationProperties::builder()
                .insert("number", u64::MAX)
                .insert("text", "true")
                .insert("bool", true)
                .build(),
        )
        .data_batch([vec![0x00, 0xff], tail])
        .build();
    Binary::from(serde_amqp::to_vec(&Serializable(message)).unwrap())
}

fn peek(page: Page, include_payload: bool) -> Output {
    let (management, seen) = http_fixture(Some(("200 OK", NS)));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let fixture = Fixture::new(&format!(
            "Endpoint=sb://{address};SharedAccessKeyName=fixture;SharedAccessKey={SECRET};\
             UseDevelopmentEmulator=true;ManagementEndpoint=http://{management}/"
        ));
        let start = START.to_string();
        let mut command = fixture.command(&[
            "message",
            "peek",
            "--topic",
            "events",
            "--subscription",
            "fulfillment",
            "--source",
            "transfer-dead-letter",
            "--limit",
            "1",
            "--from-sequence",
            &start,
        ]);
        if include_payload {
            command.arg("--include-payload");
        }
        let (done, finished) = tokio::sync::oneshot::channel();
        let process = command.spawn().unwrap();
        let child_id = process.id();
        let child = tokio::task::spawn_blocking(move || {
            let output = process.wait_with_output().unwrap();
            let _ = done.send(());
            output
        });
        let ((), output) = tokio::time::timeout(WAIT, async {
            tokio::join!(
                Box::pin(peer(listener, address, finished, page, child_id)),
                child
            )
        })
        .await
        .unwrap();
        assert!(
            seen.recv_timeout(WAIT)
                .unwrap()
                .starts_with("GET /$namespaceinfo")
        );
        output.unwrap()
    })
}

#[test]
#[ignore = "requires an isolated, unlocked Secret Service session; see docs/cli.md"]
fn loopback_transfer_subscription_keeps_sequence_bytes_and_types() {
    let result = value(&peek(Page::Multipart, true), 0);
    let row = &result["items"][0];
    assert_eq!(row["source"], "transfer-dead-letter");
    assert_eq!(row["sequence_number"], i64::MAX.to_string());
    assert_eq!(row["enqueued_sequence_number"], START.to_string());
    assert_eq!(row["body_size_bytes"], 3);
    assert_eq!(row["payload"]["data"], "AP+A");
    assert_eq!(
        row["typed_message_id"],
        serde_json::json!({"type": "ulong", "value": "42"})
    );
    assert_eq!(
        row["typed_correlation_id"],
        serde_json::json!({"type": "string", "value": "42"})
    );
    assert!(
        row["application_properties"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!({
                "name": "number", "value": {"type": "ulong", "value": u64::MAX.to_string()},
            }))
    );
}

#[test]
#[ignore = "requires an isolated, unlocked Secret Service session; see docs/cli.md"]
fn loopback_reports_budget_and_amqp_authorization_failures() {
    let metadata = value(&peek(Page::Oversized, false), 0);
    let row = &metadata["items"][0];
    assert_eq!(row["body_size_bytes"], 16 * 1024 * 1024 + 2);
    assert!(row.get("payload").is_none());
    let budget = value(&peek(Page::Oversized, true), 4);
    assert_eq!(budget["count"], 0);
    assert_eq!(budget["error"]["kind"], "failed");
    assert_eq!(
        budget["error"]["message"],
        "The page exceeds the payload budget; use a smaller limit."
    );
    assert_eq!(
        value(&peek(Page::Denied, false), 3)["error"]["kind"],
        "authorization"
    );
}

#[test]
#[ignore = "requires an isolated, unlocked Secret Service session; see docs/cli.md"]
fn loopback_cancellation_during_link_teardown_is_reported() {
    let result = value(&peek(Page::CancelOnDetach, true), 130);
    assert_eq!(result["count"], 0);
    assert_eq!(result["error"]["kind"], "cancelled");
}
