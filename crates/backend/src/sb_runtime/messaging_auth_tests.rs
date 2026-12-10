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
use fe2o3_amqp::types::primitives::{Timestamp, Value};
use fe2o3_amqp::{Delivery, Receiver, Sender};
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
        scope: None,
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
        self.respond(request, status).await;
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
        self.respond(request, status).await;
    }

    async fn respond(&mut self, request: Delivery<String>, status: u16) {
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
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // Keep both ends of the scoped connection fixture together.
async fn scoped_sas_connect_requires_a_granted_link_and_excludes_namespace_management() {
    use crate::{Command, Event};
    use sift_core::{NamespaceProfile, SecretString};

    for (path, signed_path, is_topic, listening, allowed, session_id) in [
        (QUEUE, QUEUE, false, true, true, None),
        (QUEUE, QUEUE, false, true, true, Some("scoped-session")),
        (QUEUE, QUEUE, false, false, true, None),
        (QUEUE, QUEUE, false, false, false, None),
        (QUEUE, QUEUE, true, false, true, None),
        (
            "orders/Subscriptions/billing",
            "orders%2Fsubscriptions%2Fbilling",
            false,
            true,
            true,
            None,
        ),
    ] {
        let (listener, addr) = listener().await;
        // Deliberately leave the HTTP listener unserved; a management request
        // during connect would stall instead of reaching the scoped AMQP peer.
        let (http, management_addr) = self::listener().await;
        let resource = format!("amqp://{addr}/{path}");
        let management = format!("{resource}/$management");
        let conn = format!(
            "Endpoint=sb://{addr};SharedAccessKeyName=listen;SharedAccessKey=offline-fixture;\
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
            let (_connection, mut session, mut cbs) = CbsPeer::accept(listener).await;
            if !is_topic && !listening {
                cbs.reply_to_scoped_sas(&resource, signed_path, 401).await;
            }
            cbs.reply_to_scoped_sas(&resource, signed_path, if allowed { 202 } else { 403 })
                .await;
            if !allowed {
                finished.await.unwrap();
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
                let _ = sender.close().await;
                let _ = requests.close().await;
                let _ = replies.close().await;
            } else {
                // Keep the handles alive until the client sees the connect event.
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
                .recv_timeout(BOUND)
                .expect("bounded backend connect result");
            if allowed {
                assert!(
                    matches!(connected, Event::ConnectedEntity { req: actual, ns: actual_ns, entity, session_id: verified, .. }
                    if actual == req && actual_ns == ns && entity == expected_scope && verified.as_deref() == session_id)
                );
                let req = backend.next_request();
                backend.send(Command::ListQueues { req, ns });
                assert!(
                    matches!(events.recv_timeout(BOUND).unwrap(), Event::Queues {
                    req: actual, result: Err(error), .. } if actual == req && error.message.contains("unavailable"))
                );
                let req = backend.next_request();
                backend.send(Command::PeekMessages {
                    req,
                    ns,
                    source: MessageSource {
                        entity: EntityPath::Queue("unrelated".into()),
                        dead_letter: false,
                    },
                    from_seq: None,
                    count: 1,
                });
                assert!(
                    matches!(events.recv_timeout(BOUND).unwrap(), Event::Messages {
                    req: actual, result: Err(error), .. } if actual == req && error.message.contains("outside"))
                );
            } else {
                assert!(
                    matches!(connected, Event::Connected { req: actual, result: Err(error), .. }
                    if actual == req && error.message.contains("403"))
                );
            }
            done.send(()).unwrap();
        });
        timeout(BOUND, async {
            let ((), result) = tokio::join!(peer, client);
            result.unwrap();
        })
        .await
        .expect("bounded scoped fixture");
        assert!(
            timeout(Duration::from_millis(40), http.accept())
                .await
                .is_err()
        );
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
            assert_eq!(&delivery.body().0[..], PAYLOAD.as_bytes());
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
            .send(
                &EntityPath::Queue(QUEUE.to_owned()),
                vec![ServiceBusMessage::new(PAYLOAD.as_bytes())],
            )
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
                &MessageSource {
                    entity: target.clone(),
                    dead_letter: true,
                },
                ReceiveMode::PeekLock,
                1,
                BOUND,
            )
            .await
            .expect("receive locked original");
        let lock = rows[0].lock_token.as_deref().expect("original has a lock");
        let result = rt
            .resubmit_locked(&target, lock, &CancellationToken::new())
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
