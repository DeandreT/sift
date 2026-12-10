//! Loopback CBS only: the pinned SDK's cloud constructor supplies no way to
//! trust a fixture CA. Its unsecured constructor is used here with synthetic
//! tokens, but both constructors use the same SDK AMQP/CBS implementation.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use azure_core::credentials::{AccessToken, TokenCredential, TokenRequestOptions};
use fe2o3_amqp::acceptor::{
    ConnectionAcceptor, LinkAcceptor, LinkEndpoint, ListenerConnectionHandle,
    ListenerSessionHandle, SaslAnonymousMechanism, SessionAcceptor,
};
use fe2o3_amqp::types::definitions::{AmqpError, Error};
use fe2o3_amqp::types::messaging::DeliveryAnnotations;
use fe2o3_amqp::types::messaging::{Data, Message, Outcome, Properties, TargetArchetype};
use fe2o3_amqp::types::primitives::{SimpleValue, Timestamp, Value};
use fe2o3_amqp::{Receiver, Sender};
use sift_core::message::PropertyValue;
use time::OffsetDateTime;
use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;
use tokio::time::timeout;

use super::*;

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
    assert!(addr.ip().is_loopback());
    let client = ServiceBusClient::unsecured()
        .new_from_token_credential(
            addr.to_string(),
            credential,
            client_options(TransportType::AmqpTcp, purpose),
        )
        .await
        .expect("open SDK connection and CBS links");
    SbRuntime {
        client,
        receivers: HashMap::new(),
        senders: HashMap::new(),
        locked: HashMap::new(),
        sessions: HashMap::new(),
        shutting_down: false,
    }
}

async fn accept_receiver(session: &mut ListenerSessionHandle, address: &str) -> Receiver {
    let attach = session.next_incoming_attach().await.expect("sender attach");
    let Some(TargetArchetype::Target(target)) = attach.target.as_deref() else {
        panic!("missing ordinary target");
    };
    assert_eq!(target.address.as_deref(), Some(address));
    let LinkEndpoint::Receiver(receiver) = LinkAcceptor::new()
        .accept_incoming_attach(attach, session)
        .await
        .expect("accept sender link")
    else {
        panic!("expected a sender attach");
    };
    receiver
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

#[tokio::test]
async fn transfer_peek_uses_its_own_queue_and_subscription_management_paths() {
    use fe2o3_amqp::types::primitives::OrderedMap;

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
        let client = async {
            let mut runtime = runtime(addr, Arc::clone(&credential)).await;
            assert!(
                runtime
                    .peek(&source, Some(104), 7)
                    .await
                    .unwrap()
                    .is_empty()
            );
            assert!(
                runtime
                    .receive_deferred(&source, vec![104])
                    .await
                    .unwrap_err()
                    .message
                    .contains("browse-only")
            );
            assert!(
                runtime
                    .settle(&source, "token", Disposition::Complete)
                    .await
                    .unwrap_err()
                    .message
                    .contains("browse-only")
            );
            runtime.shutdown().await;
            let _ = done.send(());
        };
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
        let outcome = self.replies.send(response).await.expect("CBS reply");
        assert!(matches!(outcome, Outcome::Accepted(_)), "{outcome:?}");
        resource
    }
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
    let (listener, addr) = listener().await;
    let credential = Arc::new(RecordingCredential::new());
    let entity = format!("amqp://{addr}/{QUEUE}");
    let dlq = format!("{QUEUE}/$DeadLetterQueue");
    let source = format!("amqp://{addr}/{dlq}");
    let peer = async {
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
        let _target_requests = accept_receiver(&mut session, &format!("{QUEUE}/$management")).await;
        let _target_replies = accept_sender(&mut session, &format!("{QUEUE}/$management")).await;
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
    };
    let client = async {
        let mut rt = runtime_for(addr, Arc::clone(&credential), ConnectionPurpose::Publish).await;
        let target = EntityPath::Queue(QUEUE.into());
        let rows = rt
            .receive(
                &MessageSource::dead_letter(target.clone()),
                ReceiveMode::PeekLock,
                1,
                BOUND,
            )
            .await
            .expect("receive locked original");
        let lock = rows[0].lock_token.as_deref().expect("original has a lock");
        let result = rt
            .resubmit_locked(
                &MessageSource::dead_letter(target.clone()),
                &target,
                lock,
                &CancellationToken::new(),
            )
            .await;
        let original_is_locked = rt.locked.contains_key(lock);
        rt.shutdown().await;
        (result, original_is_locked)
    };
    let ((), (result, original_is_locked)) = timeout(BOUND, async { tokio::join!(peer, client) })
        .await
        .expect("complete loopback rejected publish and link cleanup");
    let err = result.expect_err("a rejected publish must not look successful");
    assert!(err.message.contains("destination queue is full"), "{err}");
    assert!(err.message.contains("original was not completed"), "{err}");
    assert!(original_is_locked, "the original was not completed");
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
