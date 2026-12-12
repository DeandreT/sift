use std::net::{SocketAddr, TcpListener as Socket};
use std::process::{Command, Output};

use fe2o3_amqp::acceptor::{
    ConnectionAcceptor, LinkAcceptor, LinkEndpoint, ListenerSessionHandle, SaslAnonymousMechanism,
    SessionAcceptor,
};
#[cfg(target_os = "linux")]
use fe2o3_amqp::link::DetachError;
use fe2o3_amqp::types::messaging::{
    ApplicationProperties, Message, MessageAnnotations, Properties, TargetArchetype,
    message::__private::Serializable,
};
use fe2o3_amqp::types::primitives::{Binary, OrderedMap, SimpleValue, Value};
use fe2o3_amqp::{Receiver, Sender};
use serde_json::{Value as Json, json};
use tokio::net::TcpListener;

use super::{Fixture, SECRET, WAIT, http_fixture, http_responses, value};

pub(super) const NS: &str = r#"<entry xmlns="http://www.w3.org/2005/Atom"><title>fixture</title>
<content type="application/xml"><NamespaceInfo xmlns="http://schemas.microsoft.com/netservices/2010/10/servicebus/connect">
<Name>fixture</Name></NamespaceInfo></content></entry>"#;
const TRANSFER: &str = "events/Subscriptions/fulfillment/$Transfer/$DeadLetterQueue";
const LISTEN_QUEUE: &str = "scoped-orders";
const START: i64 = 9_007_199_254_740_993;

#[derive(Clone, Copy)]
enum Page {
    Multipart,
    Triage,
    Oversized,
    Denied,
    At(i64),
    End(i64),
    #[cfg(target_os = "linux")]
    CancelOnDetach,
}

impl Page {
    fn start(self) -> i64 {
        match self {
            Self::At(sequence) | Self::End(sequence) => sequence,
            _ => START,
        }
    }
}

pub(super) async fn requests(session: &mut ListenerSessionHandle, path: &str) -> Receiver {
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

pub(super) async fn replies(session: &mut ListenerSessionHandle, path: &str) -> Sender {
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

pub(super) async fn authorize(requests: &mut Receiver, replies: &mut Sender, resource: &str) {
    authorize_with_token(requests, replies, resource, None).await;
}

pub(super) async fn authorize_with_token(
    requests: &mut Receiver,
    replies: &mut Sender,
    resource: &str,
    expected_token: Option<&str>,
) {
    authorize_cbs(requests, replies, resource, expected_token, None, 202).await;
}

pub(super) async fn authorize_scoped(
    requests: &mut Receiver,
    replies: &mut Sender,
    resource: &str,
    encoded_entity: &str,
    status: u16,
) {
    authorize_cbs(
        requests,
        replies,
        resource,
        None,
        Some(encoded_entity),
        status,
    )
    .await;
}

async fn authorize_cbs(
    requests: &mut Receiver,
    replies: &mut Sender,
    resource: &str,
    expected_token: Option<&str>,
    encoded_scope: Option<&str>,
    status: u16,
) {
    let request = requests.recv::<String>().await.unwrap();
    if let Some(token) = expected_token {
        assert!(
            request.body() == token,
            "expected the fixture SAS token on CBS"
        );
    }
    let props = request.message().application_properties.as_ref().unwrap();
    assert_eq!(
        props.get("operation"),
        Some(&SimpleValue::from("put-token"))
    );
    assert_eq!(props.get("name"), Some(&SimpleValue::from(resource)));
    if let Some(entity) = encoded_scope {
        assert_eq!(
            props.get("type"),
            Some(&SimpleValue::from("servicebus.windows.net:sastoken"))
        );
        let audience = format!("sr=amqp%3A%2F%2F127.0.0.1%2F{entity}");
        assert!(
            request.body().split('&').any(|part| part == audience),
            "the scoped grant must use the exact entity audience",
        );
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
    let response = Message::builder()
        .properties(Properties::builder().correlation_id(id).build())
        .application_properties(
            ApplicationProperties::builder()
                .insert("status-code", status)
                .insert(
                    "status-description",
                    if status == 202 {
                        "Accepted"
                    } else {
                        "Unauthorized access"
                    },
                )
                .build(),
        )
        .value(Value::Null)
        .build();
    if status == 403 {
        drop(replies.send_batchable(response).await.unwrap());
    } else {
        replies.send(response).await.unwrap();
    }
}

async fn read_links(
    session: &mut ListenerSessionHandle,
    cbs_requests: &mut Receiver,
    cbs_replies: &mut Sender,
    entity: &str,
    path: &str,
    listen_only: bool,
) -> (Sender, Receiver, Sender) {
    let scope = listen_only.then_some(LISTEN_QUEUE);
    authorize_cbs(cbs_requests, cbs_replies, entity, None, scope, 202).await;
    let peeker = replies(session, entity).await;
    authorize_cbs(
        cbs_requests,
        cbs_replies,
        &format!("{entity}/$management"),
        None,
        scope,
        202,
    )
    .await;
    let management = format!("{path}/$management");
    let request_link = requests(session, &management).await;
    let reply_link = replies(session, &management).await;
    (peeker, request_link, reply_link)
}

async fn peer(
    listener: &TcpListener,
    address: SocketAddr,
    finished: tokio::sync::oneshot::Receiver<()>,
    page: Page,
    child_id: u32,
    listen_only: bool,
) {
    let (stream, _) = listener.accept().await.unwrap();
    let mut conn = ConnectionAcceptor::builder()
        .container_id("sift-cli-peek-fixture")
        .sasl_acceptor(SaslAnonymousMechanism::new())
        .build()
        .accept(stream)
        .await
        .unwrap();
    let mut session = SessionAcceptor::new().accept(&mut conn).await.unwrap();
    let mut cbs_requests = requests(&mut session, "$cbs").await;
    let mut cbs_replies = replies(&mut session, "$cbs").await;
    let path = if listen_only { LISTEN_QUEUE } else { TRANSFER };
    let entity = format!("amqp://{address}/{path}");
    // Scoped connection verifies a receive grant using a delivery link first.
    // Accept only the queue's receive and entity-management links.
    let verification = if listen_only {
        Some(
            read_links(
                &mut session,
                &mut cbs_requests,
                &mut cbs_replies,
                &entity,
                path,
                true,
            )
            .await,
        )
    } else {
        None
    };
    let (peek_link, mut request_link, mut reply_link) = read_links(
        &mut session,
        &mut cbs_requests,
        &mut cbs_replies,
        &entity,
        path,
        listen_only,
    )
    .await;
    respond_to_peek(&mut request_link, &mut reply_link, page).await;

    #[cfg(target_os = "linux")]
    let mut peek_link = peek_link;
    #[cfg(target_os = "linux")]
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
    #[cfg(windows)]
    let _ = child_id;
    let _ = finished.await;
    drop((peek_link, verification));
}

async fn respond_to_peek(request_link: &mut Receiver, reply_link: &mut Sender, page: Page) {
    let request = request_link
        .recv::<OrderedMap<String, Value>>()
        .await
        .unwrap();
    assert_eq!(
        request
            .message()
            .application_properties
            .as_ref()
            .and_then(|props| props.get("operation")),
        Some(&SimpleValue::from("com.microsoft:peek-message"))
    );
    assert_eq!(
        request.body().get("from-sequence-number"),
        Some(&Value::Long(page.start()))
    );
    assert_eq!(
        request.body().get("message-count"),
        Some(&Value::Int(if matches!(page, Page::Triage) {
            4
        } else {
            1
        }))
    );
    let id = request
        .message()
        .properties
        .as_ref()
        .unwrap()
        .message_id
        .clone()
        .unwrap();
    request_link.accept(&request).await.unwrap();

    let status = match page {
        Page::Denied => 403_u16,
        Page::End(_) => 204,
        _ => 200,
    };
    let reply = Message::builder()
        .properties(Properties::builder().correlation_id(id).build())
        .application_properties(
            ApplicationProperties::builder()
                .insert("status-code", status)
                .build(),
        );
    if status != 200 {
        reply_link
            .send(reply.value(Value::Null).build())
            .await
            .unwrap();
        return;
    }
    let messages = if matches!(page, Page::Triage) {
        triage_messages()
    } else {
        vec![encoded_message(page)]
    };
    let rows: Vec<_> = messages
        .into_iter()
        .map(|message| OrderedMap::from_iter([("message".to_owned(), message)]))
        .collect();
    reply_link
        .send(
            reply
                .value(OrderedMap::from_iter([("messages".to_owned(), rows)]))
                .build(),
        )
        .await
        .unwrap();
}

fn encoded_message(page: Page) -> Binary {
    let tail = match page {
        Page::Oversized => vec![0x80; 16 * 1024 * 1024],
        _ => vec![0x80],
    };
    let (sequence, id) = match page {
        Page::At(sequence) => (sequence, u64::try_from(sequence).unwrap()),
        _ => (i64::MAX, 42),
    };
    let message = Message::builder()
        .properties(
            Properties::builder()
                .message_id(id)
                .correlation_id("42".to_owned())
                .build(),
        )
        .message_annotations(
            MessageAnnotations::builder()
                .insert("x-opt-sequence-number", sequence)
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

async fn run_peer(
    mut command: Command,
    listener: &TcpListener,
    page: Page,
    listen_only: bool,
) -> Output {
    let address = listener.local_addr().unwrap();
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
            Box::pin(peer(
                listener,
                address,
                finished,
                page,
                child_id,
                listen_only
            )),
            child
        )
    })
    .await
    .unwrap();
    output.unwrap()
}

fn transfer_fixture(address: SocketAddr, management: SocketAddr) -> Fixture {
    Fixture::new(&format!(
        "Endpoint=sb://{address};SharedAccessKeyName=fixture;SharedAccessKey={SECRET};\
         UseDevelopmentEmulator=true;ManagementEndpoint=http://{management}/"
    ))
}

fn transfer_command(fixture: &Fixture, cursor: i64) -> Command {
    fixture.command(&[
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
        &cursor.to_string(),
    ])
}

fn triage_messages() -> Vec<Binary> {
    ["keep Alpha", "skip Excluded", "keep Zulu", "keep Mid"]
        .into_iter()
        .zip(0_i64..)
        .map(|(subject, offset)| {
            let message = Message::builder()
                .properties(
                    Properties::builder()
                        .message_id(format!("fixture-{}", offset + 1))
                        .subject(subject)
                        .build(),
                )
                .message_annotations(
                    MessageAnnotations::builder()
                        .insert("x-opt-sequence-number", START + offset)
                        .build(),
                )
                .application_properties(
                    ApplicationProperties::builder()
                        .insert("number", u64::MAX)
                        .build(),
                )
                .data_batch([vec![0x00, 0xff, 0x80]])
                .build();
            Binary::from(serde_amqp::to_vec(&Serializable(message)).unwrap())
        })
        .collect()
}

fn peek(page: Page, include_payload: bool) -> Output {
    let options = if include_payload {
        vec!["--include-payload"]
    } else {
        Vec::new()
    };
    invoke(page, "peek", &options)
}

fn invoke(page: Page, verb: &str, options: &[&str]) -> Output {
    let (management, seen) = http_fixture(Some(("200 OK", NS)));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fixture = transfer_fixture(listener.local_addr().unwrap(), management);
        let mut command = fixture.command(&[
            "message",
            verb,
            "--topic",
            "events",
            "--subscription",
            "fulfillment",
            "--source",
            "transfer-dead-letter",
            "--limit",
            if matches!(page, Page::Triage) {
                "4"
            } else {
                "1"
            },
            "--from-sequence",
            &page.start().to_string(),
        ]);
        command.args(options);
        let output = run_peer(command, &listener, page, false).await;
        assert!(
            seen.recv_timeout(WAIT)
                .unwrap()
                .starts_with("GET /$namespaceinfo")
        );
        output
    })
}

#[test]
#[ignore = "requires the isolated credential fixture; see docs/cli.md"]
fn loopback_transfer_peek_continues_without_duplicates_and_ends_empty() {
    let (management, requests) = http_responses([Some(("200 OK", NS)); 3]);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fixture = transfer_fixture(listener.local_addr().unwrap(), management);
        let mut cursor = START;
        for expected in [START, START + 1] {
            let output = run_peer(
                transfer_command(&fixture, cursor),
                &listener,
                Page::At(expected),
                false,
            )
            .await;
            let page = value(&output, 0);
            assert_eq!(page["status"], "ok");
            assert_eq!(page["count"], 1);
            let [row] = page["items"].as_array().unwrap().as_slice() else {
                panic!("expected one message at limit 1");
            };
            let sequence = row["sequence_number"]
                .as_str()
                .unwrap()
                .parse::<i64>()
                .unwrap();
            assert_eq!(sequence, expected);
            assert_eq!(
                row["typed_message_id"],
                json!({"type": "ulong", "value": expected.to_string()})
            );
            cursor = sequence + 1;
        }

        let mut command = transfer_command(&fixture, cursor);
        command.args(["--output", "jsonl"]);
        let output = run_peer(command, &listener, Page::End(START + 2), false).await;
        assert_eq!(
            value(&output, 0),
            json!({
                "schema_version": 1, "command": "message.peek", "type": "status",
                "status": "ok", "count": 0,
            })
        );
    });
    for _ in 0..3 {
        assert_eq!(
            requests.recv_timeout(WAIT).unwrap().trim_end(),
            "GET /$namespaceinfo?api-version=2021-05 HTTP/1.1",
        );
    }
}

#[test]
#[ignore = "requires the isolated credential fixture; see docs/cli.md"]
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
#[ignore = "requires the isolated credential fixture; see docs/cli.md"]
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
#[cfg(target_os = "linux")]
#[ignore = "requires an isolated, unlocked Secret Service session; see docs/cli.md"]
fn loopback_cancellation_during_link_teardown_is_reported() {
    let result = value(&peek(Page::CancelOnDetach, true), 130);
    assert_eq!(result["count"], 0);
    assert_eq!(result["error"]["kind"], "cancelled");
}

fn assert_no_connection(socket: &Socket, message: &str) {
    assert_eq!(
        socket.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock,
        "{message}",
    );
}

#[test]
#[ignore = "requires the isolated credential fixture; see docs/cli.md"]
fn loopback_listen_only_scope_peeks_exact_queue_without_namespace_management() {
    let management = Socket::bind("127.0.0.1:0").unwrap();
    let amqp = Socket::bind("127.0.0.1:0").unwrap();
    for socket in [&management, &amqp] {
        socket.set_nonblocking(true).unwrap();
    }
    let endpoint = amqp.local_addr().unwrap();
    let management_endpoint = management.local_addr().unwrap();
    let fixture = Fixture::new(&format!(
        "Endpoint=sb://{endpoint};SharedAccessKeyName=listen;SharedAccessKey={SECRET};\
         UseDevelopmentEmulator=true;ManagementEndpoint=http://{management_endpoint}/;\
         EntityPath={LISTEN_QUEUE}"
    ));
    for args in [
        vec!["entity", "list"],
        vec!["entity", "get", "--queue", LISTEN_QUEUE],
        vec![
            "message",
            "peek",
            "--queue",
            "Scoped-orders",
            "--limit",
            "1",
        ],
        vec!["message", "peek", "--queue", "unrelated", "--limit", "1"],
    ] {
        let result = value(&fixture.command(&args).output().unwrap(), 3);
        assert_eq!(result["error"]["kind"], "authorization");
        assert_eq!(result["count"], 0);
        assert_no_connection(&amqp, "out-of-scope operations must not reach AMQP");
        assert_no_connection(&management, "out-of-scope operations must not reach HTTP");
    }

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let start = START.to_string();
    let output = runtime.block_on(async {
        let listener = TcpListener::from_std(amqp).unwrap();
        run_peer(
            fixture.command(&[
                "message",
                "peek",
                "--queue",
                LISTEN_QUEUE,
                "--limit",
                "1",
                "--from-sequence",
                &start,
                "--output",
                "jsonl",
            ]),
            &listener,
            Page::Multipart,
            true,
        )
        .await
    });
    assert_eq!(
        output.status.code(),
        Some(0),
        "{:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stderr, b"");
    assert_no_connection(
        &management,
        "scoped connect and Peek must not contact namespace HTTP",
    );

    let text = std::str::from_utf8(&output.stdout).unwrap();
    assert!(text.ends_with('\n') && !text.contains(SECRET));
    let records: Vec<Json> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let [item, status] = records.as_slice() else {
        panic!("expected a single item and one terminal status");
    };
    assert_eq!(item["schema_version"], 1);
    assert_eq!(item["command"], "message.peek");
    assert_eq!(item["type"], "item");
    let message = &item["item"];
    assert_eq!(
        message["entity"],
        json!({"kind": "queue", "queue": LISTEN_QUEUE})
    );
    assert_eq!(message["source"], "main");
    assert_eq!(message["sequence_number"], i64::MAX.to_string());
    assert_eq!(message["enqueued_sequence_number"], start);
    assert_eq!(
        message["typed_message_id"],
        json!({"type": "ulong", "value": "42"})
    );
    assert_eq!(message["body_size_bytes"], 3);
    assert!(message.get("payload").is_none());
    assert_eq!(
        status,
        &json!({
            "schema_version": 1, "command": "message.peek", "type": "status", "status": "ok", "count": 1,
        })
    );
}

#[test]
#[ignore = "requires a disposable OS credential store; see docs/cli.md"]
fn loopback_profile_check_verifies_exact_scoped_subscription_without_namespace_management() {
    use std::io::ErrorKind;

    const SCOPE: &str = "Orders/Subscriptions/Billing";
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        for (status, exit) in [(202, 0), (403, 3)] {
            let management = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            management.set_nonblocking(true).unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let management_address = management.local_addr().unwrap();
            let fixture = Fixture::new(&format!(
                "Endpoint=sb://{address};SharedAccessKeyName=listen;SharedAccessKey={SECRET};\
                 EntityPath={SCOPE};UseDevelopmentEmulator=true;\
                 ManagementEndpoint=http://{management_address}/"
            ));
            let mut command = fixture.command(&["profile", "check"]);
            let (done, finished) = tokio::sync::oneshot::channel();
            let child = tokio::task::spawn_blocking(move || {
                let output = command.output().unwrap();
                let _ = done.send(());
                output
            });
            let peer = async {
                let (stream, _) = listener.accept().await.unwrap();
                let mut conn = ConnectionAcceptor::builder()
                    .container_id("sift-cli-profile-check-fixture")
                    .sasl_acceptor(SaslAnonymousMechanism::new())
                    .build()
                    .accept(stream)
                    .await
                    .unwrap();
                let mut session = SessionAcceptor::new().accept(&mut conn).await.unwrap();
                let mut cbs_requests = requests(&mut session, "$cbs").await;
                let mut cbs_replies = replies(&mut session, "$cbs").await;
                let entity = format!("amqp://{address}/{SCOPE}");
                authorize_cbs(&mut cbs_requests, &mut cbs_replies, &entity, None, None, status).await;
                if status == 202 {
                    let link = replies(&mut session, &entity).await;
                    authorize(&mut cbs_requests, &mut cbs_replies, &format!("{entity}/$management")).await;
                    let node = format!("{SCOPE}/$management");
                    let req = requests(&mut session, &node).await;
                    let reply = replies(&mut session, &node).await;
                    finished.await.unwrap();
                    drop((link, req, reply));
                } else {
                    finished.await.unwrap();
                }
            };
            let ((), output) =
                tokio::time::timeout(WAIT, async { tokio::join!(Box::pin(peer), child) }).await.unwrap();
            let response = value(&output.unwrap(), exit);
            if status == 202 {
                assert_eq!(response["items"][0]["connection"], "verified");
                assert_eq!(response["items"][0]["access"], "messaging_only");
                assert_eq!(
                    response["items"][0]["scope"],
                    serde_json::json!({"kind":"subscription","topic":"Orders","subscription":"Billing"})
                );
            } else {
                assert_eq!(response["error"]["kind"], "authorization");
            }
            // Topology cannot use even the exact saved messaging entity.
            let denied = fixture.command(&[
                "entity", "get", "--topic", "Orders", "--subscription", "Billing",
            ]).output().unwrap();
            assert_eq!(value(&denied, 3)["error"]["kind"], "authorization");
            assert_eq!(management.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
        }
    });
}

#[test]
#[ignore = "requires a disposable OS credential store; see docs/cli.md"]
fn loopback_triage_exports_each_exact_scope_as_typed_templates_and_display_csv() {
    let dir = tempfile::tempdir().unwrap();
    let first = START.to_string();
    let second = (START + 1).to_string();
    let options = [
        "--filter",
        "keep",
        "--search-column",
        "subject",
        "--sort",
        "subject",
        "--descending",
        "--select",
        &second,
        "--select",
        &first,
    ];
    let result = value(&invoke(Page::Triage, "peek", &options), 0);
    let rows = result["items"].as_array().unwrap();
    let ids: Vec<_> = rows
        .iter()
        .map(|row| row["message_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["fixture-3", "fixture-4", "fixture-1"]);
    assert_eq!(rows[0]["selected"], false);
    assert_eq!(rows[1]["selected"], false);
    assert_eq!(rows[2]["selected"], true);

    for (scope, order) in [
        ("loaded", &[1, 2, 3, 4][..]),
        ("filtered", &[3, 4, 1][..]),
        ("selected", &[1, 2][..]),
    ] {
        let sequences: Vec<_> = order
            .iter()
            .map(|id| (START + id - 1).to_string())
            .collect();
        let ids: Vec<_> = order.iter().map(|id| format!("fixture-{id}")).collect();
        for format in ["jsonl", "csv"] {
            let path = dir.path().join(format!("{scope}.{format}"));
            let mut args = options.to_vec();
            args.extend([
                "--scope",
                scope,
                "--format",
                format,
                "--out",
                path.to_str().unwrap(),
            ]);
            let result = value(&invoke(Page::Triage, "export", &args), 0);
            assert_eq!(
                result["items"][0]["sequences"],
                serde_json::json!(sequences)
            );

            let data = std::fs::read(path).unwrap();
            if format == "jsonl" {
                let batch = sift_core::message_batch::ImportedBatch::parse(&data).unwrap();
                assert_eq!(batch.items().len(), ids.len());
                for (item, id) in batch.items().iter().zip(&ids) {
                    let message = &item.message;
                    assert_eq!(message.message_id.as_deref(), Some(id.as_str()));
                    assert_eq!(
                        message.raw_bytes.as_deref(),
                        Some([0x00, 0xff, 0x80].as_slice())
                    );
                    assert_eq!(
                        message.application_properties,
                        [(
                            "number".into(),
                            sift_core::message::PropertyValue::Ulong(u64::MAX)
                        )]
                    );
                }
            } else {
                assert!(sift_core::message_batch::ImportedBatch::parse(&data).is_err());
                let csv = std::str::from_utf8(&data).unwrap();
                let rows: Vec<_> = csv.lines().skip(1).collect();
                assert_eq!(rows.len(), ids.len());
                for (row, id) in rows.iter().zip(&ids) {
                    assert_eq!(row.split(',').nth(3), Some(format!("\"{id}\"").as_str()));
                }
            }
        }
    }
}
