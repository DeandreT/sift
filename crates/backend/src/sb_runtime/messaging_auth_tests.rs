//! Loopback CBS only: the pinned SDK's cloud constructor supplies no way to
//! trust a fixture CA. Its unsecured constructor is used here with synthetic
//! tokens, but both constructors use the same SDK AMQP/CBS implementation.

use std::net::{Shutdown, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use azure_core::credentials::{AccessToken, TokenCredential, TokenRequestOptions};
use fe2o3_amqp::acceptor::{
    ConnectionAcceptor, LinkAcceptor, LinkEndpoint, ListenerConnectionHandle,
    ListenerSessionHandle, SaslAnonymousMechanism, SessionAcceptor,
};
use fe2o3_amqp::types::definitions::{AmqpError, Error};
use fe2o3_amqp::types::messaging::{Data, Message, Outcome, Properties, TargetArchetype};
use fe2o3_amqp::types::messaging::{DeliveryAnnotations, MessageAnnotations};
use fe2o3_amqp::types::primitives::{
    Array, OrderedMap, SimpleValue, Symbol, Timestamp, Uuid, Value,
};
use fe2o3_amqp::{Delivery, Receiver, Sender};
use sift_core::message::PropertyValue;
use time::OffsetDateTime;
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

use super::*;
use crate::bridge::{HeldDelivery, LockAction, LockOutcome};

#[path = "session_state_wire_tests.rs"]
mod session_state_wire_tests;

const SCOPE: &str = "https://servicebus.azure.net/.default";
const INITIAL_TOKEN: &str = "offline-initial-token";
const ROTATED_TOKEN: &str = "offline-rotated-token";
const QUEUE: &str = "offline-auth";
const DENIAL: &str = "offline fixture denied token";
const PAYLOAD: &str = "fixture payload";
const BOUND: Duration = Duration::from_secs(10);
const LIFETIME: Duration = Duration::from_secs(30);

#[derive(Debug)]
struct RecordingCredential {
    expiry: OffsetDateTime,
    rotated: AtomicBool,
    calls: Mutex<Vec<Vec<String>>>,
}

impl RecordingCredential {
    fn new() -> Self {
        Self {
            expiry: OffsetDateTime::now_utc() + LIFETIME,
            rotated: AtomicBool::new(false),
            calls: Mutex::default(),
        }
    }
}

#[async_trait::async_trait]
impl TokenCredential for RecordingCredential {
    async fn get_token(
        &self,
        scopes: &[&str],
        options: Option<TokenRequestOptions>,
    ) -> azure_core::Result<AccessToken> {
        assert!(options.is_none());
        self.calls
            .lock()
            .expect("credential calls")
            .push(scopes.iter().map(|scope| (*scope).to_owned()).collect());
        assert_eq!(scopes, [SCOPE]);
        let (token, expiry) = if self.rotated.load(Ordering::Relaxed) {
            (ROTATED_TOKEN, self.expiry + time::Duration::hours(1))
        } else {
            (INITIAL_TOKEN, self.expiry)
        };
        Ok(AccessToken::new(token, expiry))
    }
}

async fn listener() -> (TcpListener, SocketAddr) {
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind the loopback CBS peer");
    let addr = listener.local_addr().expect("peer address");
    (listener, addr)
}

async fn runtime(addr: SocketAddr, credential: Arc<RecordingCredential>) -> SbRuntime {
    runtime_for(addr, credential, ConnectionPurpose::Standard).await
}

async fn runtime_for(
    addr: SocketAddr,
    credential: Arc<RecordingCredential>,
    purpose: ConnectionPurpose,
) -> SbRuntime {
    runtime_with_options(
        addr,
        credential,
        client_options(TransportType::AmqpTcp, purpose),
    )
    .await
}

async fn runtime_with_options(
    addr: SocketAddr,
    credential: Arc<RecordingCredential>,
    options: ServiceBusClientOptions,
) -> SbRuntime {
    assert!(addr.ip().is_loopback());
    let client = WithCustomRetryPolicy::<RuntimeRetry>::unsecured()
        .new_from_token_credential(addr.to_string(), credential, options)
        .await
        .expect("open SDK connection and CBS links");
    SbRuntime {
        client,
        scope: None,
        receivers: HashMap::new(),
        peekers: HashMap::new(),
        senders: HashMap::new(),
        locked: HashMap::new(),
        sessions: HashMap::new(),
        shutting_down: false,
    }
}

async fn accept_receiver(session: &mut ListenerSessionHandle, address: &str) -> Receiver {
    accept_receiver_with_limit(session, address, None).await
}

async fn accept_receiver_with_limit(
    session: &mut ListenerSessionHandle,
    address: &str,
    max_size: Option<u64>,
) -> Receiver {
    let attach = session.next_incoming_attach().await.expect("sender attach");
    let Some(TargetArchetype::Target(target)) = attach.target.as_deref() else {
        panic!("missing ordinary target");
    };
    assert_eq!(target.address.as_deref(), Some(address));
    let acceptor = max_size.map_or_else(LinkAcceptor::new, |size| {
        LinkAcceptor::builder().max_message_size(size).build()
    });
    let LinkEndpoint::Receiver(receiver) = acceptor
        .accept_incoming_attach(attach, session)
        .await
        .expect("accept sender link")
    else {
        panic!("expected a sender attach");
    };
    receiver
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one continuous scenario on the negotiated loopback link
async fn imported_batch_respects_negotiated_size_and_distinguishes_a_wire_rejection() {
    use fe2o3_amqp::types::messaging::Batch;
    use sift_core::message_batch::ImportedBatch;
    use sift_core::message_file::MessageFile;

    let (listener, addr) = listener().await;
    let credential = Arc::new(RecordingCredential::new());
    let entity = format!("amqp://{addr}/{QUEUE}");
    let (done, finished) = tokio::sync::oneshot::channel();
    let peer = async {
        let (_connection, mut session, mut cbs) = CbsPeer::accept(listener).await;
        cbs.reply(&[&entity], INITIAL_TOKEN, credential.expiry, 202)
            .await;
        let mut receiver = accept_receiver_with_limit(&mut session, &entity, Some(1024)).await;
        cbs.reply(
            &[&format!("{entity}/$management")],
            INITIAL_TOKEN,
            credential.expiry,
            202,
        )
        .await;
        let _requests = accept_receiver(&mut session, &format!("{QUEUE}/$management")).await;
        let _replies = accept_sender(&mut session, &format!("{QUEUE}/$management")).await;
        let first = receiver
            .recv::<Batch<Data>>()
            .await
            .expect("two messages in a negotiated batch");
        assert_eq!(first.body().len(), 2);
        receiver
            .accept(&first)
            .await
            .expect("acknowledge first two");

        let second = receiver
            .recv::<Data>()
            .await
            .expect("bare message fits at 1024 bytes");
        assert_eq!(second.body().0.len(), 1010);
        receiver
            .reject(
                &second,
                Error::new(
                    AmqpError::ResourceLimitExceeded,
                    Some("fixture queue rejected this transfer".into()),
                    None,
                ),
            )
            .await
            .expect("reject second transfer explicitly");
        tokio::select! {
            biased;
            next = receiver.recv::<Data>() => panic!("unexpected third transfer: {next:?}"),
            result = finished => result.expect("client observed the refusal"),
        }
    };
    let client = async {
        let mut runtime =
            runtime_for(addr, Arc::clone(&credential), ConnectionPurpose::Publish).await;
        let sender = runtime
            .sender(&EntityPath::Queue(QUEUE.into()))
            .await
            .expect("attach publisher");
        let file = |borderline_bytes| {
            let body = [
                "alpha".into(),
                "beta".into(),
                "X".repeat(borderline_bytes),
                "never send".into(),
            ]
            .into_iter()
            .map(|body| {
                MessageFile::from_outbound(&OutboundMessage {
                    body,
                    ..OutboundMessage::default()
                })
                .to_json()
                .unwrap()
            })
            .collect::<Vec<_>>()
            .join(",");
            ImportedBatch::parse(format!("[{body}]").as_bytes()).expect("import test file")
        };
        let preflight = crate::backend::batch_publish::test_prepared_link(sender, file(1011)).await;
        assert_eq!(
            (preflight.sent, preflight.unknown, preflight.not_sent),
            (0, 0, 4)
        );
        assert!(
            preflight
                .detail
                .is_some_and(|detail| detail.contains("1025 bytes (transfer limit: 1024 bytes)"))
        );
        let batch = file(1010);
        let report = crate::backend::batch_publish::test_prepared_link(sender, batch).await;
        assert_eq!(
            (report.sent, report.unknown, report.not_sent),
            (2, 0, 2),
            "{report:?}"
        );
        assert!(
            report
                .detail
                .as_ref()
                .is_some_and(|detail| detail.contains("fixture queue rejected"))
        );
        done.send(()).expect("peer connected");
        runtime
    };
    timeout(BOUND, async { tokio::join!(peer, client) })
        .await
        .expect("complete loopback batch exchange");
}

async fn accept_sender(session: &mut ListenerSessionHandle, address: &str) -> Sender {
    let attach = session
        .next_incoming_attach()
        .await
        .expect("receiver attach");
    assert_eq!(
        attach
            .source
            .as_ref()
            .and_then(|source| source.address.as_deref()),
        Some(address)
    );
    let LinkEndpoint::Sender(sender) = LinkAcceptor::new()
        .accept_incoming_attach(attach, session)
        .await
        .expect("accept receiver link")
    else {
        panic!("expected a receiver attach");
    };
    sender
}

fn metadata_entries() -> Vec<OrderedMap<String, Value>> {
    use fe2o3_amqp::types::messaging::message::__private::Serializable;

    let timestamp = |ms| Value::Timestamp(Timestamp::from_milliseconds(ms));
    let times = [
        None,
        Some(Value::Int(1)),
        Some(timestamp(i64::MAX)),
        Some(timestamp(0)),
    ];
    let mut entries = Vec::new();
    for (index, time) in times.into_iter().enumerate() {
        let seq = i64::try_from(index).unwrap();
        let mut annotations = MessageAnnotations::builder()
            .insert("x-opt-sequence-number", Value::Long(seq))
            .insert("x-opt-deadletter-source", Value::Int(2));
        if let Some(time) = time {
            annotations = annotations.insert("x-opt-enqueued-time", time);
        }
        let properties = ApplicationProperties::builder()
            .insert("DeadLetterReason", 3_i32)
            .insert("DeadLetterErrorDescription", false)
            .build();
        let message = Message::builder()
            .message_annotations(annotations.build())
            .application_properties(properties)
            .data(PAYLOAD.as_bytes())
            .build();
        let encoded = serde_amqp::to_vec(&Serializable(message)).unwrap();
        entries.push(OrderedMap::from_iter([(
            "message".to_owned(),
            Value::Binary(encoded.into()),
        )]));
    }
    entries
}

#[tokio::test]
async fn archive_rejects_mixed_peek_pages_without_skipping_entries() {
    use crate::archive::reader::{Page, Stop};
    use crate::backend::archive_reader;
    use fe2o3_amqp::types::messaging::message::__private::Serializable;

    let (listener, addr) = listener().await;
    let credential = Arc::new(RecordingCredential::new());
    let address = format!("amqp://{addr}/{QUEUE}");
    let node = format!("{QUEUE}/$management");
    let (done, finished) = tokio::sync::oneshot::channel();
    let peer = async {
        let (_connection, mut session, mut cbs) = CbsPeer::accept(listener).await;
        cbs.reply(&[&address], INITIAL_TOKEN, credential.expiry, 202)
            .await;
        let _sender = accept_sender(&mut session, &address).await;
        cbs.reply(
            &[&format!("{address}/$management")],
            INITIAL_TOKEN,
            credential.expiry,
            202,
        )
        .await;
        let mut requests = accept_receiver(&mut session, &node).await;
        let mut replies = accept_sender(&mut session, &node).await;
        let entry = |value: Value| {
            let message = Message::builder()
                .message_annotations(
                    MessageAnnotations::builder()
                        .insert("x-opt-sequence-number", value)
                        .build(),
                )
                .data(PAYLOAD.as_bytes())
                .build();
            let encoded = serde_amqp::to_vec(&Serializable(message)).unwrap();
            OrderedMap::from_iter([("message".to_owned(), Value::Binary(encoded.into()))])
        };
        let missing = b"\x00\x53\x75\xa0\x07fixture".to_vec();
        let malformed = [
            OrderedMap::new(),
            OrderedMap::from_iter([("message".to_owned(), Value::Binary(missing.into()))]),
            entry(Value::Int(2)),
        ];
        let pages = malformed
            .into_iter()
            .map(|bad| vec![entry(Value::Long(1)), bad, entry(Value::Long(3))]);
        for entries in pages.chain([metadata_entries()]) {
            let request = requests.recv::<OrderedMap<String, Value>>().await.unwrap();
            let id = request
                .message()
                .properties
                .as_ref()
                .unwrap()
                .message_id
                .clone()
                .unwrap();
            requests.accept(&request).await.unwrap();
            let reply = Message::builder()
                .properties(Properties::builder().correlation_id(id).build())
                .application_properties(
                    ApplicationProperties::builder()
                        .insert("status-code", 200_u16)
                        .build(),
                )
                .value(OrderedMap::from_iter([("messages".to_owned(), entries)]))
                .build();
            replies.send(reply).await.unwrap();
        }
        let _ = finished.await;
    };
    let client = Box::pin(async {
        let mut runtime = Box::pin(runtime(addr, Arc::clone(&credential))).await;
        let source = MessageSource::main(EntityPath::Queue(QUEUE.into()));
        let mut receiver = Box::pin(runtime.create_receiver(&source)).await.unwrap();
        for _ in 0..3 {
            let page = Page { from: 0, count: 3 };
            let until = std::time::Instant::now() + BOUND;
            let result = Box::pin(archive_reader::read(&mut receiver, page, until, false)).await;
            assert_eq!(result.unwrap_err(), Stop::InvalidPage);
        }
        let page = Page { from: 0, count: 4 };
        let until = std::time::Instant::now() + BOUND;
        let rows = Box::pin(archive_reader::read(&mut receiver, page, until, true))
            .await
            .expect("checked metadata");
        assert_eq!(rows.len(), 4);
        for (index, row) in rows.iter().enumerate() {
            let metadata = &row.metadata;
            let expected = (index == 3).then_some(OffsetDateTime::UNIX_EPOCH);
            assert_eq!(metadata.enqueued_time, expected);
            assert!(metadata.dead_letter_reason.is_none());
            assert!(metadata.dead_letter_error_description.is_none());
            assert!(metadata.dead_letter_source.is_none());
        }
        let _ = done.send(());
    });
    timeout(BOUND, async { tokio::join!(peer, client) })
        .await
        .expect("strict archive Peek");
}

#[tokio::test]
async fn transfer_peek_uses_its_own_queue_and_subscription_management_paths() {
    for (entity, path) in [
        (EntityPath::Queue(QUEUE.into()), QUEUE),
        (
            EntityPath::Subscription {
                topic: "events".into(),
                name: "orders".into(),
            },
            "events/Subscriptions/orders",
        ),
    ] {
        let (listener, addr) = listener().await;
        let credential = Arc::new(RecordingCredential::new());
        let transfer_path = format!("{path}/$Transfer/$DeadLetterQueue");
        let address = format!("amqp://{addr}/{transfer_path}");
        let management_path = format!("{transfer_path}/$management");
        let management_address = format!("{address}/$management");
        let source = MessageSource {
            entity,
            sub_queue: crate::MessageSubQueue::TransferDeadLetter,
        };
        let (done, finished) = tokio::sync::oneshot::channel();
        let peer = async {
            let (_connection, mut session, mut cbs) = CbsPeer::accept(listener).await;
            cbs.reply(&[&address], INITIAL_TOKEN, credential.expiry, 202)
                .await;
            let _sender = accept_sender(&mut session, &address).await;
            cbs.reply(
                &[&management_address],
                INITIAL_TOKEN,
                credential.expiry,
                202,
            )
            .await;
            let mut requests = accept_receiver(&mut session, &management_path).await;
            let mut replies = accept_sender(&mut session, &management_path).await;
            let request = requests.recv::<OrderedMap<String, Value>>().await.unwrap();
            assert_eq!(
                request.body().get("from-sequence-number"),
                Some(&Value::Long(104))
            );
            assert_eq!(request.body().get("message-count"), Some(&Value::Int(7)));
            let correlation = request
                .message()
                .properties
                .as_ref()
                .unwrap()
                .message_id
                .clone()
                .unwrap();
            requests.accept(&request).await.unwrap();
            let response = Message::builder()
                .properties(Properties::builder().correlation_id(correlation).build())
                .application_properties(
                    ApplicationProperties::builder()
                        .insert("status-code", 204_u16)
                        .build(),
                )
                .value(Value::Null)
                .build();
            assert!(matches!(
                replies.send(response).await.unwrap(),
                Outcome::Accepted(_)
            ));
            let _ = finished.await;
        };
        // Keep the SDK futures out of the test worker's stack.
        let client = Box::pin(async {
            let mut runtime = Box::pin(runtime(addr, Arc::clone(&credential))).await;
            assert!(
                Box::pin(runtime.peek(&source, Some(104), 7, async {
                    panic!("unexpected reconnect")
                }))
                .await
                .unwrap()
                .is_empty()
            );
            assert!(
                Box::pin(runtime.receive_deferred(&source, vec![104]))
                    .await
                    .unwrap_err()
                    .message
                    .contains("browse-only")
            );
            assert!(
                runtime
                    .complete_bulk_delivery(&source, "token")
                    .await
                    .unwrap_err()
                    .message
                    .contains("browse-only")
            );
            Box::pin(runtime.shutdown()).await;
            let _ = done.send(());
        });
        timeout(BOUND, async { tokio::join!(peer, client) })
            .await
            .expect("transfer DLQ loopback");
    }
}

struct CbsPeer {
    requests: Receiver,
    replies: Sender,
}

impl CbsPeer {
    async fn accept(
        listener: TcpListener,
    ) -> (ListenerConnectionHandle, ListenerSessionHandle, Self) {
        let (stream, _) = listener.accept().await.expect("SDK connects");
        Self::accept_stream(stream).await
    }

    async fn accept_stream(
        stream: TcpStream,
    ) -> (ListenerConnectionHandle, ListenerSessionHandle, Self) {
        let mut connection = ConnectionAcceptor::builder()
            .container_id("sift-offline-cbs")
            .sasl_acceptor(SaslAnonymousMechanism::new())
            .build()
            .accept(stream)
            .await
            .expect("accept SDK AMQP connection");
        let mut session = SessionAcceptor::new()
            .accept(&mut connection)
            .await
            .expect("accept SDK session");
        let cbs = Self {
            requests: accept_receiver(&mut session, "$cbs").await,
            replies: accept_sender(&mut session, "$cbs").await,
        };
        (connection, session, cbs)
    }

    async fn reply(
        &mut self,
        resources: &[&str],
        token: &str,
        expiry: OffsetDateTime,
        status: u16,
    ) -> String {
        let request = self.requests.recv::<String>().await.expect("CBS put-token");
        assert_eq!(request.body(), token);
        let props = request
            .message()
            .application_properties
            .as_ref()
            .expect("CBS request properties");
        for (key, value) in [("operation", "put-token"), ("type", "jwt")] {
            assert_eq!(props.get(key), Some(&SimpleValue::from(value)));
        }
        let Some(SimpleValue::String(resource)) = props.get("name") else {
            panic!("missing CBS resource");
        };
        assert!(resources.contains(&resource.as_str()), "{resource}");
        let resource = resource.clone();
        assert_eq!(
            props.get("expiration"),
            Some(&SimpleValue::Timestamp(Timestamp::from(expiry)))
        );
        self.respond(request, status, false).await;
        resource
    }

    async fn reply_to_scoped_sas(&mut self, resource: &str, sas_resource: &str, status: u16) {
        let request = self.requests.recv::<String>().await.expect("CBS put-token");
        let field = format!("sr=amqp%3A%2F%2F127.0.0.1%2F{sas_resource}");
        assert!(
            request.body().split('&').any(|part| part == field),
            "must sign the entity audience"
        );
        let props = request
            .message()
            .application_properties
            .as_ref()
            .expect("CBS props");
        assert_eq!(props.get("name"), Some(&SimpleValue::from(resource)));
        assert_eq!(
            props.get("type"),
            Some(&SimpleValue::from("servicebus.windows.net:sastoken"))
        );
        self.respond(request, status, status == 403).await;
    }

    async fn respond(&mut self, request: Delivery<String>, status: u16, terminal: bool) {
        let request_id = request
            .message()
            .properties
            .as_ref()
            .and_then(|p| p.message_id.clone())
            .expect("CBS request ID");
        self.requests
            .accept(&request)
            .await
            .expect("settle CBS request");
        let response = Message::builder()
            .properties(Properties::builder().correlation_id(request_id).build())
            .application_properties(
                ApplicationProperties::builder()
                    .insert("status-code", status)
                    .insert(
                        "status-description",
                        if status == 202 { "Accepted" } else { DENIAL },
                    )
                    .build(),
            )
            .value(Value::Null)
            .build();
        if terminal {
            // The client drops the rejected connection once it sees the final
            // denial. Queue the response, but let the correlated connect
            // result prove delivery rather than waiting for a disposition
            // that can be lost to that teardown.
            drop(
                self.replies
                    .send_batchable(response)
                    .await
                    .expect("queue the final CBS denial"),
            );
        } else {
            let outcome = self.replies.send(response).await.expect("CBS reply");
            assert!(matches!(outcome, Outcome::Accepted(_)), "{outcome:?}");
        }
    }
}

async fn reply_empty_peek(mut requests: Receiver, mut replies: Sender) {
    let request = requests.recv::<OrderedMap<String, Value>>().await.unwrap();
    assert_eq!(request.body().get("message-count"), Some(&Value::Int(1)));
    let correlation = request
        .message()
        .properties
        .as_ref()
        .unwrap()
        .message_id
        .clone()
        .unwrap();
    requests.accept(&request).await.unwrap();
    let response = Message::builder()
        .properties(Properties::builder().correlation_id(correlation).build())
        .application_properties(
            ApplicationProperties::builder()
                .insert("status-code", 204_u16)
                .build(),
        )
        .value(Value::Null)
        .build();
    assert!(matches!(
        replies.send(response).await.unwrap(),
        Outcome::Accepted(_)
    ));
}

async fn acknowledge_session_release(
    mut sender: Sender,
    mut requests: Receiver,
    mut replies: Sender,
) {
    use fe2o3_amqp::link::{DetachError, LinkStateError, RecvError};

    // The SDK drains and closes the receiver before closing its management
    // pair. Initiating teardown here can race disposal and fail the probe.
    assert!(matches!(
        sender.on_detach().await,
        DetachError::ClosedByRemote
    ));
    sender.close().await.expect("acknowledge session release");
    // Receiver::recv acknowledges the remote close itself.
    assert!(matches!(
        requests.recv::<OrderedMap<String, Value>>().await,
        Err(RecvError::LinkStateError(LinkStateError::RemoteClosed))
    ));
    assert!(matches!(
        replies.on_detach().await,
        DetachError::ClosedByRemote
    ));
    replies.close().await.expect("acknowledge reply link close");
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // Keep both ends of the scoped connection fixture together.
async fn scoped_sas_connect_requires_a_granted_link_and_excludes_namespace_management() {
    use crate::{Command, EntityDescription, Event, MutationOp};
    use sift_core::{NamespaceProfile, SecretString};

    // A case runs the production link probe and a follow-up command or
    // reconnecting publisher. Leave both phases room on a busy CI runner.
    const CASE_WAIT: Duration = Duration::from_secs(30);

    for (path, signed_path, is_topic, listening, allowed, session_id, preminted) in [
        (QUEUE, QUEUE, false, true, true, None, false),
        (QUEUE, QUEUE, false, true, true, None, true),
        (
            QUEUE,
            QUEUE,
            false,
            true,
            true,
            Some("scoped-session"),
            false,
        ),
        (QUEUE, QUEUE, false, false, true, None, false),
        (QUEUE, QUEUE, false, false, false, None, false),
        (QUEUE, QUEUE, true, false, true, None, false),
        (
            "orders/Subscriptions/billing",
            "orders%2Fsubscriptions%2Fbilling",
            false,
            true,
            true,
            None,
            false,
        ),
    ] {
        let (listener, addr) = listener().await;
        // Deliberately leave the HTTP listener unserved; a management request
        // during connect would stall instead of reaching the scoped AMQP peer.
        let (http, management_addr) = self::listener().await;
        let resource = format!("amqp://{addr}/{path}");
        let management = format!("{resource}/$management");
        let credential = if preminted {
            let expiry = (OffsetDateTime::now_utc() + time::Duration::hours(1)).unix_timestamp();
            format!(
                "SharedAccessSignature=SharedAccessSignature sig=offline-fixture&se={expiry}&\
                 skn=listen&sr=amqp%3A%2F%2F127.0.0.1%2F{signed_path}"
            )
        } else {
            "SharedAccessKeyName=listen;SharedAccessKey=offline-fixture".into()
        };
        let conn = format!(
            "Endpoint=sb://{addr};{credential};\
             UseDevelopmentEmulator=true;ManagementEndpoint=http://{management_addr}/;EntityPath={path}"
        );
        let expected_scope: EntityPath = NamespaceConnection::parse(&conn)
            .unwrap()
            .data_scope(is_topic)
            .unwrap()
            .unwrap()
            .into();
        let (done, finished) = tokio::sync::oneshot::channel();
        let peer = async {
            let (stream, _) = listener.accept().await.unwrap();
            let (_connection, mut session, mut cbs) = CbsPeer::accept_stream(stream).await;
            if !is_topic && !listening {
                cbs.reply_to_scoped_sas(&resource, signed_path, 401).await;
            }
            cbs.reply_to_scoped_sas(&resource, signed_path, if allowed { 202 } else { 403 })
                .await;
            if !allowed {
                let mut finished = finished;
                tokio::select! {
                    biased;
                    attach = session.next_incoming_attach() => {
                        assert!(attach.is_none(), "a denied connection must not attach an entity link");
                        finished.await.unwrap();
                    }
                    result = &mut finished => result.unwrap(),
                }
                return;
            }
            let (sender, _receiver) = if listening {
                (Some(accept_sender(&mut session, &resource).await), None)
            } else {
                (None, Some(accept_receiver(&mut session, &resource).await))
            };
            cbs.reply_to_scoped_sas(&management, signed_path, 202).await;
            let node = format!("{path}/$management");
            let requests = accept_receiver(&mut session, &node).await;
            let replies = accept_sender(&mut session, &node).await;
            if let Some(id) = session_id {
                let sender = sender.expect("peer accepted a session receiver");
                let filter = sender
                    .source()
                    .as_ref()
                    .and_then(|source| source.filter.as_ref());
                assert!(
                    format!("{filter:?}").contains(id),
                    "expected the named session filter"
                );
                acknowledge_session_release(sender, requests, replies).await;
            } else {
                if listening {
                    // Ordinary Peek opens a separate zero-prefetch link.
                    cbs.reply_to_scoped_sas(&resource, signed_path, 202).await;
                    let _peeker = accept_sender(&mut session, &resource).await;
                    cbs.reply_to_scoped_sas(&management, signed_path, 202).await;
                    let peek_requests = accept_receiver(&mut session, &node).await;
                    let peek_replies = accept_sender(&mut session, &node).await;
                    reply_empty_peek(peek_requests, peek_replies).await;
                } else {
                    // Normal Send uses its own no-retry publisher connection.
                    let (stream, _) = listener.accept().await.unwrap();
                    let (_publisher, mut publish_session, mut publish_cbs) =
                        CbsPeer::accept_stream(stream).await;
                    publish_cbs
                        .reply_to_scoped_sas(&resource, signed_path, 202)
                        .await;
                    let mut receiver = accept_receiver(&mut publish_session, &resource).await;
                    publish_cbs
                        .reply_to_scoped_sas(&management, signed_path, 202)
                        .await;
                    let _requests = accept_receiver(&mut publish_session, &node).await;
                    let _replies = accept_sender(&mut publish_session, &node).await;
                    let delivery = receiver.recv::<Data>().await.unwrap();
                    assert_eq!(&delivery.body().0[..], b"scoped send");
                    receiver.accept(&delivery).await.unwrap();
                }
                finished.await.unwrap();
                drop((sender, requests, replies));
                return;
            }
            finished.await.unwrap();
        };
        let client = tokio::task::spawn_blocking(move || {
            let (backend, events) = crate::spawn(Arc::new(|| {}));
            let mut profile = NamespaceProfile::new_connection_string("offline scoped".into());
            profile.sas_entity_is_topic = is_topic;
            profile.scope_session_id = session_id.map(str::to_owned);
            let ns = profile.id;
            let req = backend.next_request();
            backend.send(Command::Connect {
                req,
                profile,
                secret: SecretString::from(conn),
            });
            let connected = events
                .recv_timeout(CASE_WAIT)
                .expect("bounded backend connect result");
            if allowed {
                assert!(
                    matches!(connected, Event::ConnectedEntity { req: actual, ns: actual_ns, entity, session_id: verified, .. }
                    if actual == req && actual_ns == ns && entity == expected_scope && verified.as_deref() == session_id)
                );
                let req = backend.next_request();
                backend.send(Command::ListQueues { req, ns });
                assert!(
                    matches!(events.recv_timeout(CASE_WAIT).unwrap(), Event::Queues {
                    req: actual, result: Err(error), .. } if actual == req && error.message.contains("unavailable"))
                );
                if let EntityPath::Subscription { topic, name } = &expected_scope {
                    let req = backend.next_request();
                    backend.send(Command::CreateEntity {
                        req,
                        ns,
                        desc: EntityDescription::Rule(sift_mgmt::RuleProperties {
                            topic: topic.clone(),
                            subscription: name.clone(),
                            name: "local-preview".into(),
                            filter: sift_mgmt::RuleFilter::True,
                            action: None,
                        }),
                    });
                    assert!(matches!(
                        events.recv_timeout(CASE_WAIT).unwrap(),
                        Event::Mutated { req: actual, op: MutationOp::Created, result: Err(error), .. }
                            if actual == req && error.message.contains("management are unavailable")
                    ));
                }
                let req = backend.next_request();
                backend.send(Command::PeekMessages {
                    req,
                    ns,
                    source: MessageSource::main(EntityPath::Queue("unrelated".into())),
                    from_seq: None,
                    count: 1,
                });
                assert!(
                    matches!(events.recv_timeout(CASE_WAIT).unwrap(), Event::Messages {
                    req: actual, result: Err(error), .. } if actual == req && error.message.contains("outside"))
                );
                let req = backend.next_request();
                backend.send(Command::SendMessages {
                    req,
                    ns,
                    target: EntityPath::Queue("unrelated".into()),
                    messages: vec![OutboundMessage::default()],
                });
                assert!(
                    matches!(events.recv_timeout(CASE_WAIT).unwrap(), Event::Sent {
                    req: actual, result: Err(error), .. } if actual == req && error.message.contains("outside"))
                );
                if session_id.is_none() {
                    let req = backend.next_request();
                    if listening {
                        backend.send(Command::PeekMessages {
                            req,
                            ns,
                            source: MessageSource::main(expected_scope),
                            from_seq: None,
                            count: 1,
                        });
                        assert!(
                            matches!(events.recv_timeout(CASE_WAIT).unwrap(), Event::Messages {
                            req: actual, result: Ok(rows), .. } if actual == req && rows.is_empty())
                        );
                    } else {
                        backend.send(Command::SendMessages {
                            req,
                            ns,
                            target: expected_scope,
                            messages: vec![OutboundMessage {
                                body: "scoped send".into(),
                                ..Default::default()
                            }],
                        });
                        assert!(
                            matches!(events.recv_timeout(CASE_WAIT).unwrap(), Event::Sent {
                            req: actual, result: Ok(_), .. } if actual == req)
                        );
                    }
                }
            } else {
                assert!(
                    matches!(connected, Event::Connected { req: actual, ns: actual_ns, result: Err(error) }
                    if actual == req && actual_ns == ns && error.message.contains("403"))
                );
            }
            done.send(()).unwrap();
        });
        let result = timeout(CASE_WAIT, async {
            let ((), result) = tokio::join!(peer, client);
            result.unwrap();
        })
        .await;
        assert!(
            result.is_ok(),
            "scoped fixture timed out for {path}: topic={is_topic}, listen={listening}, \
             allowed={allowed}, session={session_id:?}, pre-minted={preminted}"
        );
        assert!(
            timeout(Duration::from_millis(40), http.accept())
                .await
                .is_err()
        );
        if !allowed {
            assert!(
                timeout(Duration::from_millis(40), listener.accept())
                    .await
                    .is_err(),
                "a denied connection must not open a second AMQP connection"
            );
        }
    }
}

#[test]
fn only_a_session_requirement_retries_the_scoped_receive_probe() {
    assert!(needs_session_link(
        "amqp:not-allowed: It is not possible for an entity that requires sessions to create a non-sessionful message receiver."
    ));
    assert!(needs_session_link(
        "The link source is a session-enabled entity; a receiver without a session filter is not allowed."
    ));
    for refused in [
        "not authorized to listen",
        "401 Unauthorized",
        "session lock lost",
        "timed out",
    ] {
        assert!(!needs_session_link(refused), "{refused}");
    }
}

#[tokio::test]
async fn scoped_probe_requires_an_entity_link_after_cbs_accepts_the_token() {
    let (listener, addr) = listener().await;
    let credential = Arc::new(RecordingCredential::new());
    let resource = format!("amqp://{addr}/{QUEUE}");
    let peer = async {
        let (mut connection, mut session, mut cbs) = CbsPeer::accept(listener).await;
        cbs.reply(&[&resource], INITIAL_TOKEN, credential.expiry, 202)
            .await;
        assert!(
            session.next_incoming_attach().await.is_some(),
            "client opened the entity link"
        );
        let _ = connection
            .close_with_error(Error::new(
                AmqpError::UnauthorizedAccess,
                Some(DENIAL.into()),
                None,
            ))
            .await;
    };
    let client = async {
        let mut runtime = runtime(addr, Arc::clone(&credential)).await;
        let topic = EntityPath::Topic(QUEUE.into());
        runtime.restrict_to(Some(topic.clone()));
        assert!(runtime.verify_entity(&topic, None).await.is_err());
        assert!(runtime.senders.is_empty());
    };
    timeout(BOUND, async { tokio::join!(peer, client) })
        .await
        .unwrap();
}

#[tokio::test]
async fn first_peek_recovers_the_connection_after_a_receive() {
    exercise_peek_fallback(true).await;
}

#[tokio::test]
async fn stalled_peek_attach_does_not_retire_the_owning_receiver() {
    exercise_peek_fallback(false).await;
}

#[allow(clippy::too_many_lines)] // two real AMQP connection lifecycles
async fn exercise_peek_fallback(drop_original: bool) {
    let (listener, addr) = listener().await;
    let credential = Arc::new(RecordingCredential::new());
    let entity = format!("amqp://{addr}/{QUEUE}");
    let management = format!("{QUEUE}/$management");
    let (received, received_signal) = tokio::sync::oneshot::channel();
    let (disconnected, disconnected_signal) = tokio::sync::oneshot::channel();
    let peer = async {
        let (stream, _) = listener.accept().await.expect("initial connection");
        let stream = stream.into_std().unwrap();
        let disconnect = stream.try_clone().unwrap();
        let (_original_connection, mut original_session, mut original_cbs) =
            CbsPeer::accept_stream(TcpStream::from_std(stream).unwrap()).await;
        original_cbs
            .reply(&[&entity], INITIAL_TOKEN, credential.expiry, 202)
            .await;
        let mut deliveries = accept_sender(&mut original_session, &entity).await;
        original_cbs
            .reply(
                &[&format!("{entity}/$management")],
                INITIAL_TOKEN,
                credential.expiry,
                202,
            )
            .await;
        let _original_requests = accept_receiver(&mut original_session, &management).await;
        let _original_replies = accept_sender(&mut original_session, &management).await;
        let message = Message::builder()
            .delivery_annotations(
                DeliveryAnnotations::builder()
                    .insert("x-opt-lock-token", Value::Uuid([5; 16].into()))
                    .build(),
            )
            .data(PAYLOAD.as_bytes())
            .build();
        let settlement = deliveries
            .send_batchable(message)
            .await
            .expect("deliver message");
        received_signal.await.expect("the delivery was registered");
        if drop_original {
            disconnect.shutdown(Shutdown::Both).unwrap();
            disconnected.send(()).unwrap();
        } else {
            original_cbs
                .reply(&[&entity], INITIAL_TOKEN, credential.expiry, 202)
                .await;
            // Leave only the new Peek link's attach unanswered. The original
            // socket and delivery links can still accept the settlement.
            original_session
                .next_incoming_attach()
                .await
                .expect("stalled Peek attach");
        }

        let (_connection, mut session, mut cbs) = CbsPeer::accept(listener).await;
        cbs.reply(&[&entity], INITIAL_TOKEN, credential.expiry, 202)
            .await;
        let _receiver = accept_sender(&mut session, &entity).await;
        cbs.reply(
            &[&format!("{entity}/$management")],
            INITIAL_TOKEN,
            credential.expiry,
            202,
        )
        .await;
        let mut requests = accept_receiver(&mut session, &management).await;
        let mut replies = accept_sender(&mut session, &management).await;
        let request = requests
            .recv::<OrderedMap<String, Value>>()
            .await
            .expect("recovered Peek request");
        let props = request.message().application_properties.as_ref().unwrap();
        assert_eq!(
            props.get("operation"),
            Some(&SimpleValue::from("com.microsoft:peek-message"))
        );
        let id = request
            .message()
            .properties
            .as_ref()
            .and_then(|p| p.message_id.clone())
            .unwrap();
        requests.accept(&request).await.unwrap();
        let response = Message::builder()
            .properties(Properties::builder().correlation_id(id).build())
            .application_properties(
                ApplicationProperties::builder()
                    .insert("status-code", 204_u16)
                    .build(),
            )
            .value(OrderedMap::<String, Vec<OrderedMap<String, Value>>>::new())
            .build();
        replies.send(response).await.expect("empty Peek reply");
        if !drop_original {
            assert!(matches!(
                settlement.await.expect("original settled"),
                Outcome::Accepted(_)
            ));
        }
    };
    let client = async {
        let mut rt = Box::pin(runtime(addr, Arc::clone(&credential))).await;
        let source = MessageSource::main(EntityPath::Queue(QUEUE.into()));
        let rows = Box::pin(rt.receive(&source, ReceiveMode::PeekLock, 1, BOUND))
            .await
            .expect("receive the original delivery");
        let delivery = HeldDelivery {
            sequence_number: rows[0].sequence_number,
            lock_token: rows[0].lock_token.clone().unwrap(),
        };
        received.send(()).unwrap();
        if drop_original {
            disconnected_signal.await.unwrap();
        }
        let reconnect =
            Box::pin(async { Ok(Box::pin(runtime(addr, Arc::clone(&credential))).await) });
        assert!(
            Box::pin(rt.peek(&source, None, 1, reconnect))
                .await
                .expect("Peek recovers")
                .is_empty()
        );
        if !drop_original {
            assert_eq!(
                rt.act_on_lock(
                    &source,
                    &delivery,
                    &LockAction::Settle(Disposition::Complete)
                )
                .await,
                LockOutcome::Submitted,
            );
        }
    };
    timeout(BOUND, async { tokio::join!(peer, client) })
        .await
        .expect("receive and recover exchange");
}

fn routing_message() -> Vec<ServiceBusMessage> {
    build_messages(&[OutboundMessage {
        body: PAYLOAD.into(),
        application_properties: vec![
            ("enabled".into(), PropertyValue::Bool(true)),
            ("priority".into(), PropertyValue::Int(3)),
            ("enabledText".into(), "true".into()),
            ("priorityText".into(), "3".into()),
        ],
        ..OutboundMessage::default()
    }])
    .expect("valid typed properties")
}

fn assert_routing_message(message: &Message<Data>) {
    assert_eq!(&message.body.0[..], PAYLOAD.as_bytes());
    let properties = message.application_properties.as_ref().unwrap();
    for (key, expected) in [
        ("enabled", SimpleValue::Bool(true)),
        ("priority", SimpleValue::Int(3)),
        ("enabledText", SimpleValue::from("true")),
        ("priorityText", SimpleValue::from("3")),
    ] {
        assert_eq!(properties.get(key), Some(&expected), "{key}");
    }
}

async fn exercise_cbs(accept: bool) {
    let (listener, addr) = listener().await;
    let credential = Arc::new(RecordingCredential::new());
    let expiry = credential.expiry;
    let entity = format!("amqp://{addr}/{QUEUE}");
    let management = format!("{entity}/$management");
    let (rotate, rotated) = tokio::sync::oneshot::channel();
    let (done, finished) = tokio::sync::oneshot::channel();
    let peer = async {
        let (_connection, mut session, mut cbs) = CbsPeer::accept(listener).await;
        cbs.reply(
            &[&entity],
            INITIAL_TOKEN,
            expiry,
            if accept { 202 } else { 401 },
        )
        .await;
        if accept {
            let mut queue = accept_receiver(&mut session, &entity).await;
            cbs.reply(&[&management], INITIAL_TOKEN, expiry, 202).await;
            let management_node = format!("{QUEUE}/$management");
            let _requests = accept_receiver(&mut session, &management_node).await;
            let _replies = accept_sender(&mut session, &management_node).await;
            let delivery = queue.recv::<Data>().await.expect("authorized delivery");
            assert_routing_message(delivery.message());
            queue
                .accept(&delivery)
                .await
                .expect("settle authorized delivery");
            rotated.await.expect("advance the SDK's refresh timer");
            // Both links have the same expiry. Their refresh order is unspecified.
            let rotated_expiry = expiry + time::Duration::hours(1);
            let resources = [entity.as_str(), management.as_str()];
            let first = cbs
                .reply(&resources, ROTATED_TOKEN, rotated_expiry, 202)
                .await;
            let second = cbs
                .reply(&resources, ROTATED_TOKEN, rotated_expiry, 202)
                .await;
            assert_ne!(first, second, "each link must renew");
        } else {
            // Keep the connection alive until Sift receives the refusal. An
            // attempted entity attach means the SDK did not honor the refusal.
            tokio::select! {
                biased;
                attach = session.next_incoming_attach() => panic!("unexpected attach after 401: {attach:?}"),
                result = finished => result.expect("Sift observed the refusal"),
            }
        }
    };
    let client = async {
        let mut runtime = runtime(addr, Arc::clone(&credential)).await;
        assert!(
            credential
                .calls
                .lock()
                .expect("credential calls")
                .is_empty()
        );
        let result = runtime
            .send(&EntityPath::Queue(QUEUE.to_owned()), routing_message())
            .await;
        if accept {
            assert_eq!(result.expect("Sift sends after CBS accepts"), 1);
            credential.rotated.store(true, Ordering::Relaxed);
            rotate.send(()).expect("peer waits for rotation");
            // The SDK schedules refresh using Tokio time but checks whether to
            // replace its cached token against wall time. The initial token is
            // already within the pinned SDK's expiry buffer.
            tokio::time::pause();
            tokio::time::advance(LIFETIME + Duration::from_secs(1)).await;
            tokio::time::resume();
        } else {
            let err = result.expect_err("Sift must not send after CBS rejects");
            assert!(err.message.contains("401"), "{err}");
            assert!(err.message.contains(DENIAL), "{err}");
            assert!(!err.message.contains(INITIAL_TOKEN), "{err}");
            assert!(
                runtime.senders.is_empty(),
                "refused link must not be cached"
            );
            done.send(()).expect("peer is still connected");
        }
        runtime
    };
    // Keep Sift's client alive while the peer observes refresh traffic. The
    // watchdog must account for the synthetic Tokio clock jump.
    let watchdog = if accept {
        BOUND + LIFETIME + Duration::from_secs(1)
    } else {
        BOUND
    };
    timeout(watchdog, async {
        tokio::join!(peer, client);
    })
    .await
    .expect("complete loopback CBS exchange");
    assert_eq!(
        credential.calls.lock().expect("credential calls").len(),
        if accept { 3 } else { 1 }
    );
}

#[tokio::test]
async fn rejected_resubmit_does_not_complete_the_original() {
    assert_rejected_replay(None).await;
}

#[tokio::test]
async fn rejected_routed_replay_preserves_the_original_lock() {
    for mode in [ReplayMode::Copy, ReplayMode::Move] {
        assert_rejected_replay(Some(mode)).await;
    }
}

#[allow(clippy::too_many_lines)] // ordered peer exchange plus legacy and routed assertions
async fn assert_rejected_replay(routed: Option<ReplayMode>) {
    let (listener, addr) = listener().await;
    let credential = Arc::new(RecordingCredential::new());
    let target_name = if routed.is_some() {
        "offline-repair"
    } else {
        QUEUE
    };
    let entity = format!("amqp://{addr}/{target_name}");
    let dlq = format!("{QUEUE}/$DeadLetterQueue");
    let source = format!("amqp://{addr}/{dlq}");
    // The in-process peer and client share one test worker. Box their
    // futures so the join and client don't store the large futures inline.
    let peer = Box::pin(async {
        let (_connection, mut session, mut cbs) = CbsPeer::accept(listener).await;
        cbs.reply(&[&source], INITIAL_TOKEN, credential.expiry, 202)
            .await;
        let mut original = accept_sender(&mut session, &source).await;
        cbs.reply(
            &[&format!("{source}/$management")],
            INITIAL_TOKEN,
            credential.expiry,
            202,
        )
        .await;
        let _source_requests = accept_receiver(&mut session, &format!("{dlq}/$management")).await;
        let _source_replies = accept_sender(&mut session, &format!("{dlq}/$management")).await;
        let message = Message::builder()
            .delivery_annotations(
                DeliveryAnnotations::builder()
                    .insert("x-opt-lock-token", Value::Uuid([3; 16].into()))
                    .build(),
            )
            .data(PAYLOAD.as_bytes())
            .build();
        let disposition = original
            .send_batchable(message)
            .await
            .expect("deliver original DLQ message");
        tokio::pin!(disposition);

        cbs.reply(&[&entity], INITIAL_TOKEN, credential.expiry, 202)
            .await;
        let mut destination = accept_receiver(&mut session, &entity).await;
        cbs.reply(
            &[&format!("{entity}/$management")],
            INITIAL_TOKEN,
            credential.expiry,
            202,
        )
        .await;
        let management = format!("{target_name}/$management");
        let _target_requests = accept_receiver(&mut session, &management).await;
        let _target_replies = accept_sender(&mut session, &management).await;
        let copy = destination
            .recv::<Data>()
            .await
            .expect("receive publish attempt");
        assert_eq!(&copy.body().0[..], PAYLOAD.as_bytes());
        destination
            .reject(
                &copy,
                Error::new(
                    AmqpError::ResourceLimitExceeded,
                    Some("destination queue is full".into()),
                    None,
                ),
            )
            .await
            .expect("reject the publish");

        tokio::select! {
            biased;
            outcome = &mut disposition => panic!("original received a disposition after rejected publish: {outcome:?}"),
            _ = original.on_detach() => {}
        }
    });
    let client = Box::pin(async {
        let mut rt = Box::pin(runtime_for(
            addr,
            Arc::clone(&credential),
            ConnectionPurpose::Publish,
        ))
        .await;
        let target = EntityPath::Queue(target_name.into());
        let source = MessageSource::dead_letter(EntityPath::Queue(QUEUE.into()));
        let rows = Box::pin(rt.receive(&source, ReceiveMode::PeekLock, 1, BOUND))
            .await
            .expect("receive locked original");
        let lock = rows[0].lock_token.as_deref().expect("original has a lock");
        if let Some(mode) = routed {
            Box::pin(rt.prepare_publish(&target))
                .await
                .expect("prepare sender");
            let mut sender = rt.senders.remove(target_name).expect("prepared sender");
            let outcome = Box::pin(rt.route_held(
                &source,
                &ReplaySelection {
                    sequence_number: rows[0].sequence_number,
                    lock_token: lock.into(),
                },
                &mut sender,
                mode,
                &ReplayPatch::default(),
                |_| true,
            ))
            .await;
            assert!(
                matches!(&outcome, ReplayOutcome::Rejected { reason, .. } if reason.contains("destination queue is full")),
                "{outcome:?}"
            );
            assert!(
                !rt.locked
                    .get(lock)
                    .expect("held after rejection")
                    .copy_unconfirmed
            );
            rt.senders.insert(target_name.into(), sender);
        } else {
            let err =
                Box::pin(rt.resubmit_locked(&source, &target, lock, &CancellationToken::new()))
                    .await
                    .expect_err("a rejected publish must not look successful");
            assert!(err.message.contains("destination queue is full"), "{err}");
            assert!(err.message.contains("original was not completed"), "{err}");
        }
        assert!(
            rt.locked.contains_key(lock),
            "the original was not completed"
        );
        Box::pin(rt.shutdown()).await;
    });
    timeout(BOUND, async { tokio::join!(peer, client) })
        .await
        .expect("complete loopback rejected publish and link cleanup");
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one loopback exchange from link attach to settlement
async fn peeklock_mutations_use_the_owning_link_and_report_only_verified_results() {
    let (listener, addr) = listener().await;
    let credential = Arc::new(RecordingCredential::new());
    let entity = format!("amqp://{addr}/{QUEUE}");
    let management = format!("{QUEUE}/$management");
    let now = OffsetDateTime::now_utc().replace_nanosecond(0).unwrap();
    let original_deadline = now + time::Duration::minutes(1);
    let renewed_deadline = now + time::Duration::minutes(2) + time::Duration::milliseconds(123);
    let expired_deadline = now - time::Duration::minutes(1);
    let peer = async {
        let (_connection, mut session, mut cbs) = CbsPeer::accept(listener).await;
        cbs.reply(&[&entity], INITIAL_TOKEN, credential.expiry, 202)
            .await;
        let mut original = accept_sender(&mut session, &entity).await;
        cbs.reply(
            &[&format!("{entity}/$management")],
            INITIAL_TOKEN,
            credential.expiry,
            202,
        )
        .await;
        let mut requests = accept_receiver(&mut session, &management).await;
        let mut replies = accept_sender(&mut session, &management).await;
        let mut dispositions = Vec::new();
        for index in 1_u8..=7 {
            let deadline = if index == 4 {
                expired_deadline
            } else {
                original_deadline
            };
            let message = Message::builder()
                .delivery_annotations(
                    DeliveryAnnotations::builder()
                        .insert("x-opt-lock-token", Value::Uuid([index; 16].into()))
                        .build(),
                )
                .message_annotations(
                    MessageAnnotations::builder()
                        .insert("x-opt-sequence-number", Value::Long(i64::from(index)))
                        .insert("x-opt-locked-until", Value::Timestamp(deadline.into()))
                        .build(),
                )
                .data(PAYLOAD.as_bytes())
                .build();
            dispositions.push(
                original
                    .send_batchable(message)
                    .await
                    .expect("deliver original"),
            );
        }

        let mut first = dispositions.remove(0);
        let mut unchecked = dispositions.remove(4);
        for (index, reply) in [
            (1, Some((200_u16, vec![Timestamp::from(renewed_deadline)]))),
            (2, Some((200, Vec::new()))),
            (3, Some((500, Vec::new()))),
            (5, None),
        ] {
            if index == 5 {
                let Outcome::Rejected(rejected) =
                    (&mut first).await.expect("dead-letter disposition")
                else {
                    panic!("expected dead-letter rejection with metadata");
                };
                let info = rejected
                    .error
                    .expect("dead-letter error")
                    .info
                    .expect("dead-letter info");
                for (key, value) in [
                    ("DeadLetterReason", "Invalid format"),
                    ("DeadLetterErrorDescription", "Expected UTF-8: résumé"),
                ] {
                    assert_eq!(info.get(&Symbol::from(key)), Some(&Value::from(value)));
                }
                assert!(matches!(
                    (&mut unchecked).await.expect("settle unchecked lock"),
                    Outcome::Accepted(_)
                ));
            }
            let request = requests
                .recv::<OrderedMap<String, Array<Uuid>>>()
                .await
                .expect("renew request");
            let properties = request
                .message()
                .application_properties
                .as_ref()
                .expect("request properties");
            assert_eq!(
                properties.get("operation"),
                Some(&SimpleValue::from("com.microsoft:renew-lock"))
            );
            assert!(
                matches!(properties.get("associated-link-name"), Some(SimpleValue::String(name)) if !name.is_empty())
            );
            assert_eq!(
                request.body().get("lock-tokens"),
                Some(&Array(vec![[index; 16].into()]))
            );
            let request_id = request
                .message()
                .properties
                .as_ref()
                .and_then(|p| p.message_id.clone())
                .expect("request ID");
            requests.accept(&request).await.expect("settle request");
            let Some((status, timestamps)) = reply else {
                break;
            };
            let body = OrderedMap::from_iter([("expirations".to_owned(), Array(timestamps))]);
            let response = Message::builder()
                .properties(Properties::builder().correlation_id(request_id).build())
                .application_properties(
                    ApplicationProperties::builder()
                        .insert("status-code", status)
                        .insert("status-description", "synthetic renewal reply")
                        .build(),
                )
                .value(body)
                .build();
            replies.send(response).await.expect("send renewal reply");
        }

        tokio::select! {
            biased;
            request = requests.recv::<OrderedMap<String, Array<Uuid>>>() => {
                assert!(request.is_err(), "the failed renewal or another lock reached the retired link");
            }
            _ = original.on_detach() => {}
        }
    };
    let client = async {
        let mut options = client_options(TransportType::AmqpTcp, ConnectionPurpose::Standard);
        options.retry_options.try_timeout = Duration::from_secs(2);
        let mut rt = runtime_with_options(addr, Arc::clone(&credential), options).await;
        let source = MessageSource::main(EntityPath::Queue(QUEUE.into()));
        let rows = rt
            .receive(&source, ReceiveMode::PeekLock, 7, BOUND)
            .await
            .expect("receive locks");
        let [first, empty, failed, expired, late, unchecked, skipped] = rows
            .iter()
            .map(|row| HeldDelivery {
                sequence_number: row.sequence_number,
                lock_token: row.lock_token.clone().expect("lock token"),
            })
            .collect::<Vec<_>>()
            .try_into()
            .expect("all seven locks");
        let other_source = MessageSource::dead_letter(source.entity.clone());
        let wrong_sequence = HeldDelivery {
            sequence_number: 42,
            ..first.clone()
        };
        for (source, delivery) in [(&other_source, &first), (&source, &wrong_sequence)] {
            assert!(matches!(
                rt.act_on_lock(source, delivery, &LockAction::Renew).await,
                LockOutcome::Unavailable(_)
            ));
        }
        assert_eq!(
            rt.act_on_lock(&source, &expired, &LockAction::Renew).await,
            LockOutcome::Expired(expired_deadline)
        );
        assert_eq!(
            rt.act_on_lock(&source, &first, &LockAction::Renew).await,
            LockOutcome::Renewed(renewed_deadline)
        );
        assert_eq!(
            rt.locked[&first.lock_token].message.locked_until(),
            Some(renewed_deadline)
        );
        assert!(matches!(
            rt.act_on_lock(&source, &empty, &LockAction::Renew).await,
            LockOutcome::Uncertain(_)
        ));
        assert!(!rt.locked.contains_key(&empty.lock_token));
        assert!(matches!(
            rt.act_on_lock(&source, &failed, &LockAction::Renew).await,
            LockOutcome::Uncertain(_)
        ));
        assert!(rt.locked.contains_key(&first.lock_token));
        assert!(rt.locked.contains_key(&unchecked.lock_token));
        let action = LockAction::Settle(Disposition::DeadLetter {
            reason: Some("Invalid format".into()),
            description: Some("Expected UTF-8: résumé".into()),
        });
        assert_eq!(
            rt.act_on_lock(&source, &first, &action).await,
            LockOutcome::Submitted
        );
        assert!(matches!(
            rt.act_on_lock(&source, &first, &action).await,
            LockOutcome::Unavailable(_)
        ));
        assert_eq!(
            rt.act_on_lock(
                &source,
                &unchecked,
                &LockAction::Settle(Disposition::Complete)
            )
            .await,
            LockOutcome::Submitted
        );
        assert!(matches!(
            rt.act_on_lock(&source, &late, &LockAction::Renew).await,
            LockOutcome::ReceiverLost(_)
        ));
        assert!(matches!(
            rt.act_on_lock(&source, &skipped, &LockAction::Renew).await,
            LockOutcome::Unavailable(_)
        ));
        assert!(!rt.receivers.contains_key(&source));
        assert!(rt.locked.is_empty());
    };
    timeout(BOUND, async { tokio::join!(peer, client) })
        .await
        .expect("PeekLock wire exchange");
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one in-flight request exchange
async fn disconnect_signal_finishes_inflight_renewal_and_skips_the_next_lock() {
    let (listener, addr) = listener().await;
    let credential = Arc::new(RecordingCredential::new());
    let entity = format!("amqp://{addr}/{QUEUE}");
    let management = format!("{QUEUE}/$management");
    let deadline =
        OffsetDateTime::now_utc().replace_nanosecond(0).unwrap() + time::Duration::minutes(1);
    let renewed = deadline + time::Duration::seconds(10);
    let cancellation = CancellationToken::new();
    let (finish, finished) = tokio::sync::oneshot::channel();
    let peer = async {
        let (_connection, mut session, mut cbs) = CbsPeer::accept(listener).await;
        cbs.reply(&[&entity], INITIAL_TOKEN, credential.expiry, 202)
            .await;
        let mut deliveries = accept_sender(&mut session, &entity).await;
        cbs.reply(
            &[&format!("{entity}/$management")],
            INITIAL_TOKEN,
            credential.expiry,
            202,
        )
        .await;
        let mut requests = accept_receiver(&mut session, &management).await;
        let mut replies = accept_sender(&mut session, &management).await;
        for token in [8, 9] {
            let message = Message::builder()
                .delivery_annotations(
                    DeliveryAnnotations::builder()
                        .insert("x-opt-lock-token", Value::Uuid([token; 16].into()))
                        .build(),
                )
                .message_annotations(
                    MessageAnnotations::builder()
                        .insert("x-opt-locked-until", Value::Timestamp(deadline.into()))
                        .build(),
                )
                .data(PAYLOAD.as_bytes())
                .build();
            drop(
                deliveries
                    .send_batchable(message)
                    .await
                    .expect("send delivery"),
            );
        }
        let request = requests
            .recv::<OrderedMap<String, Array<Uuid>>>()
            .await
            .expect("first renewal reaches broker");
        let request_id = request
            .message()
            .properties
            .as_ref()
            .and_then(|p| p.message_id.clone())
            .expect("request ID");
        cancellation.cancel();
        requests.accept(&request).await.unwrap();
        replies
            .send(
                Message::builder()
                    .properties(Properties::builder().correlation_id(request_id).build())
                    .application_properties(
                        ApplicationProperties::builder()
                            .insert("status-code", 200_u16)
                            .build(),
                    )
                    .value(OrderedMap::from_iter([(
                        "expirations".to_owned(),
                        Array(vec![Timestamp::from(renewed)]),
                    )]))
                    .build(),
            )
            .await
            .expect("in-flight reply");
        tokio::select! {
            biased;
            request = requests.recv::<OrderedMap<String, Array<Uuid>>>() => panic!("another renewal was sent: {request:?}"),
            result = finished => result.expect("worker exits"),
        }
    };
    let client = async {
        let mut rt = runtime(addr, Arc::clone(&credential)).await;
        let source = MessageSource::main(EntityPath::Queue(QUEUE.into()));
        let rows = rt
            .receive(&source, ReceiveMode::PeekLock, 2, BOUND)
            .await
            .expect("receive two locks");
        let mut selected = rows.into_iter().map(|row| HeldDelivery {
            sequence_number: row.sequence_number,
            lock_token: row.lock_token.expect("lock token"),
        });
        let rt = tokio::sync::Mutex::new(rt);
        let first = selected.next().expect("first delivery");
        let second = selected.next().expect("second delivery");
        let action = LockAction::Renew;
        assert_eq!(
            crate::backend::try_lock_action(&rt, &cancellation, &source, &first, &action).await,
            LockOutcome::Renewed(renewed),
        );
        assert!(matches!(
            crate::backend::try_lock_action(&rt, &cancellation, &source, &second, &action).await,
            LockOutcome::NotAttempted(_),
        ));
        finish.send(()).expect("peer is listening");
        rt.into_inner().shutdown().await;
    };
    timeout(BOUND, async { tokio::join!(peer, client) })
        .await
        .expect("cancellation exchange");
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // ordered retrieval and settlement exchange
async fn deferred_settlement_is_confirmed_only_after_the_management_reply() {
    let (listener, addr) = listener().await;
    let credential = Arc::new(RecordingCredential::new());
    let entity = format!("amqp://{addr}/{QUEUE}");
    let management = format!("{QUEUE}/$management");
    let token = Uuid::from([11; 16]);
    let peer = async {
        let (_connection, mut session, mut cbs) = CbsPeer::accept(listener).await;
        cbs.reply(&[&entity], INITIAL_TOKEN, credential.expiry, 202)
            .await;
        let _deliveries = accept_sender(&mut session, &entity).await;
        cbs.reply(
            &[&format!("{entity}/$management")],
            INITIAL_TOKEN,
            credential.expiry,
            202,
        )
        .await;
        let mut requests = accept_receiver(&mut session, &management).await;
        let mut replies = accept_sender(&mut session, &management).await;
        for operation in [
            "com.microsoft:receive-by-sequence-number",
            "com.microsoft:update-disposition",
        ] {
            let request = requests.recv::<OrderedMap<String, Value>>().await.unwrap();
            let application = request.message().application_properties.as_ref().unwrap();
            assert_eq!(
                application.get("operation"),
                Some(&SimpleValue::from(operation))
            );
            let id = request
                .message()
                .properties
                .as_ref()
                .and_then(|p| p.message_id.clone())
                .unwrap();
            requests.accept(&request).await.unwrap();
            let reply = Message::builder()
                .properties(Properties::builder().correlation_id(id).build())
                .application_properties(
                    ApplicationProperties::builder()
                        .insert("status-code", 200_u16)
                        .build(),
                );
            if operation.ends_with("receive-by-sequence-number") {
                // AMQP Data descriptor (0x75), binary8, and its seven content bytes.
                let encoded = b"\x00\x53\x75\xa0\x07fixture".to_vec();
                let delivery = OrderedMap::from_iter([
                    ("message".to_owned(), Value::Binary(encoded.into())),
                    ("lock-token".to_owned(), Value::Uuid(token.clone())),
                ]);
                replies
                    .send(
                        reply
                            .value(OrderedMap::from_iter([(
                                "messages".to_owned(),
                                vec![delivery],
                            )]))
                            .build(),
                    )
                    .await
                    .unwrap();
            } else {
                assert_eq!(
                    request.body().get("disposition-status"),
                    Some(&Value::from("completed"))
                );
                assert_eq!(
                    request.body().get("lock-tokens"),
                    Some(&Value::from(Array(vec![token.clone()])))
                );
                replies
                    .send(
                        Message::builder()
                            .properties(
                                Properties::builder()
                                    .correlation_id("earlier-request".to_owned())
                                    .build(),
                            )
                            .application_properties(
                                ApplicationProperties::builder()
                                    .insert("status-code", 500_u16)
                                    .build(),
                            )
                            .value(Value::Null)
                            .build(),
                    )
                    .await
                    .expect("stale acknowledgement preceding the correlated reply");
                replies
                    .send(reply.value(Value::Null).build())
                    .await
                    .unwrap();
            }
        }
    };
    let client = async {
        let mut rt = runtime(addr, Arc::clone(&credential)).await;
        let source = MessageSource::main(EntityPath::Queue(QUEUE.into()));
        let rows = Box::pin(rt.receive_deferred(&source, vec![0]))
            .await
            .expect("decode retrieved delivery");
        let [row] = rows.as_slice() else {
            panic!("expected one deferred delivery")
        };
        assert_eq!(row.body.bytes.as_slice(), b"fixture");
        let delivery = HeldDelivery {
            sequence_number: row.sequence_number,
            lock_token: row.lock_token.clone().unwrap(),
        };
        assert_eq!(
            rt.act_on_lock(
                &source,
                &delivery,
                &LockAction::Settle(Disposition::Complete)
            )
            .await,
            LockOutcome::Settled
        );
    };
    timeout(BOUND, async { tokio::join!(peer, client) })
        .await
        .expect("management settlement exchange");
}

#[tokio::test]
async fn resubmit_cancel_during_destination_attach_does_not_publish() {
    let (listener, addr) = listener().await;
    let credential = Arc::new(RecordingCredential::new());
    let entity = format!("amqp://{addr}/{QUEUE}");
    let cancellation = CancellationToken::new();
    let (completed, client_done) = tokio::sync::oneshot::channel();
    let peer = async {
        let (_connection, mut session, mut cbs) = CbsPeer::accept(listener).await;
        cbs.reply(&[&entity], INITIAL_TOKEN, credential.expiry, 202)
            .await;
        let pending = session
            .next_incoming_attach()
            .await
            .expect("destination sender attach has started");
        let Some(TargetArchetype::Target(target)) = pending.target.as_deref() else {
            panic!("expected a destination target");
        };
        assert_eq!(target.address.as_deref(), Some(entity.as_str()));
        // A slow broker hasn't accepted the link yet; cancellation must finish
        // without waiting for its attach response or publishing anything.
        cancellation.cancel();
        client_done.await.expect("resubmit stopped during attach");
    };
    let client = async {
        let mut rt = runtime(addr, Arc::clone(&credential)).await;
        let sent = rt
            .publish_resubmit(
                &EntityPath::Queue(QUEUE.into()),
                ServiceBusMessage::new(PAYLOAD.as_bytes()),
                &cancellation,
            )
            .await
            .expect("cancelled setup is not a send failure");
        assert!(!sent);
        assert!(rt.senders.is_empty());
        completed
            .send(())
            .expect("keep peer alive through the test");
    };
    timeout(BOUND, async { tokio::join!(peer, client) })
        .await
        .expect("cancellable destination attach");
}

#[tokio::test]
async fn sdk_authorizes_backend_send_and_renews_cbs_with_rotated_token() {
    exercise_cbs(true).await;
}

#[tokio::test]
async fn sdk_cbs_refusal_is_returned_by_backend_and_does_not_cache_sender() {
    exercise_cbs(false).await;
}

#[tokio::test]
async fn backend_cloud_entra_constructor_attempts_tls_before_requesting_token() {
    let (listener, addr) = listener().await;
    let credential = Arc::new(RecordingCredential::new());
    // Profiles reject loopback; call the production constructor directly to
    // check that it still starts a TLS handshake before doing CBS.
    let authority = addr.to_string();
    let (result, ()) = timeout(BOUND, async {
        tokio::join!(
            SbRuntime::connect_entra(
                &authority,
                TransportType::AmqpTcp,
                credential.clone(),
                ConnectionPurpose::Standard,
            ),
            async {
                let (mut stream, _) = listener.accept().await.expect("SDK connects");
                let mut header = [0; 2];
                stream
                    .read_exact(&mut header)
                    .await
                    .expect("read TLS header");
                assert_eq!(header, [0x16, 0x03], "expected a TLS handshake record");
                // Close without a TLS handshake; no AMQP or credential traffic.
            }
        )
    })
    .await
    .expect("cloud constructor fails against a non-TLS peer");
    assert!(result.is_err());
    assert!(
        credential
            .calls
            .lock()
            .expect("credential calls")
            .is_empty()
    );
}
