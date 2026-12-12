use std::net::Shutdown;
use std::time::Duration;

use fe2o3_amqp::acceptor::{ConnectionAcceptor, SaslAnonymousMechanism, SessionAcceptor};
use fe2o3_amqp::types::definitions::{AmqpError, Error};
use fe2o3_amqp::types::messaging::{Body, MessageId};
use fe2o3_amqp::types::primitives::Value;
use fe2o3_amqp::{Receiver, Sender};
use serde_json::json;
use tokio::net::{TcpListener, TcpStream};

use super::peek_peer::{NS, authorize, replies, requests};
use super::{Fixture, SECRET, WAIT, http_responses, value};

pub(super) const QUEUE: &str = r#"<entry xmlns="http://www.w3.org/2005/Atom"><title>orders</title>
<content type="application/xml"><QueueDescription xmlns="http://schemas.microsoft.com/netservices/2010/10/servicebus/connect">
<Status>Active</Status></QueueDescription></content></entry>"#;

#[derive(Clone, Copy)]
pub(super) enum Fault {
    BeforeAttach,
    Refused,
    LostAck,
    HoldAck,
}

pub(super) async fn peer(listener: TcpListener, fault: Fault) -> usize {
    observed_transfers(&listener, fault).await.len()
}

pub(super) async fn observed_transfers(
    listener: &TcpListener,
    fault: Fault,
) -> Vec<Option<MessageId>> {
    let address = listener.local_addr().unwrap();
    let (stream, _) = listener.accept().await.unwrap();
    if matches!(fault, Fault::BeforeAttach) {
        return Vec::new();
    }
    let stream = stream.into_std().unwrap();
    let disconnect = stream.try_clone().unwrap();
    let mut connection = ConnectionAcceptor::builder()
        .container_id("sift-cli-publish-fixture")
        .sasl_acceptor(SaslAnonymousMechanism::new())
        .build()
        .accept(TcpStream::from_std(stream).unwrap())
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
    let (mut receiver, _links) = publisher_link(&mut session, &mut cbs, address).await;

    let first = receiver.recv::<Body<Value>>().await.unwrap();
    let first_id = first
        .message()
        .properties
        .as_ref()
        .and_then(|props| props.message_id.clone());
    if matches!(fault, Fault::Refused) {
        receiver
            .reject(
                &first,
                Error::new(AmqpError::ResourceLimitExceeded, Some(SECRET.into()), None),
            )
            .await
            .unwrap();
        // Keep the link open long enough to catch any retry of the rejected transfer.
        if let Ok(Ok(_)) =
            tokio::time::timeout(Duration::from_secs(2), receiver.recv::<Body<Value>>()).await
        {
            panic!("the client sent another transfer after explicit rejection");
        }
        return vec![first_id];
    }
    receiver.accept(&first).await.unwrap();
    let unconfirmed = receiver.recv::<Body<Value>>().await.unwrap();
    let next_id = unconfirmed
        .message()
        .properties
        .as_ref()
        .and_then(|props| props.message_id.clone());
    let observed = vec![first_id, next_id];
    if matches!(fault, Fault::HoldAck) {
        if let Ok(Ok(_)) =
            tokio::time::timeout(Duration::from_secs(10), receiver.recv::<Body<Value>>()).await
        {
            panic!("the client sent another transfer while the previous one was unconfirmed");
        }
        return observed;
    }
    disconnect.shutdown(Shutdown::Both).unwrap();
    observed
}

pub(super) async fn publisher_link(
    session: &mut fe2o3_amqp::acceptor::ListenerSessionHandle,
    cbs: &mut (Receiver, Sender),
    address: std::net::SocketAddr,
) -> (Receiver, (Receiver, Sender)) {
    let entity = format!("amqp://{address}/orders");
    authorize(&mut cbs.0, &mut cbs.1, &entity).await;
    let receiver = requests(session, &entity).await;
    authorize(&mut cbs.0, &mut cbs.1, &format!("{entity}/$management")).await;
    let management_requests = requests(session, "orders/$management").await;
    let management_replies = replies(session, "orders/$management").await;
    (receiver, (management_requests, management_replies))
}

#[test]
#[ignore = "requires a disposable credential store; see docs/cli.md"]
fn loopback_writes_keep_exact_effects_across_rejection_and_disconnect() {
    for (fault, exit, attempts, effects) in [
        (
            Fault::BeforeAttach,
            4,
            0,
            ["not_sent", "not_sent", "not_sent"],
        ),
        (Fault::Refused, 4, 1, ["not_sent", "not_sent", "not_sent"]),
        (Fault::LostAck, 6, 2, ["confirmed", "unknown", "not_sent"]),
        (Fault::HoldAck, 6, 2, ["confirmed", "unknown", "not_sent"]),
    ] {
        let (http, request) = http_responses([Some(("200 OK", NS)), Some(("200 OK", QUEUE))]);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let listener = rt.block_on(TcpListener::bind("127.0.0.1:0")).unwrap();
        let amqp = listener.local_addr().unwrap();
        let fixture = Fixture::new(&format!(
            "Endpoint=sb://{amqp};SharedAccessKeyName=dev;SharedAccessKey={SECRET};\
             UseDevelopmentEmulator=true;ManagementEndpoint=http://{http}/"
        ));
        let path = fixture.dir.path().join("batch.json");
        let rows: Vec<_> = ["east", "west", "north"]
            .into_iter()
            .map(|key| {
                json!({
                    "format": "sift-message",
                    "version": 3,
                    "body": {"encoding": "base64", "data": "AP9M"},
                    // Distinct partition keys guarantee distinct transfers in input order.
                    "partition_key": key,
                })
            })
            .collect();
        std::fs::write(&path, serde_json::to_vec(&rows).unwrap()).unwrap();
        let task = std::thread::spawn(move || {
            rt.block_on(async {
                tokio::time::timeout(WAIT, peer(listener, fault))
                    .await
                    .unwrap()
            })
        });
        let args = [
            "message",
            "batch",
            "--queue",
            "orders",
            "--file",
            path.to_str().unwrap(),
        ];
        let preview = fixture.command(&args).output().unwrap();
        assert_eq!(value(&preview, 0)["items"][0]["effect"], "preview");
        assert!(request.try_recv().is_err(), "preview must not connect");
        let deadline = if matches!(fault, Fault::HoldAck) {
            "5000"
        } else {
            "15000"
        };
        let output = fixture
            .command(&[args.as_slice(), &["--apply", "--timeout-ms", deadline]].concat())
            .output()
            .unwrap();
        let receipt = value(&output, exit);
        assert_eq!(receipt["count"], 3);
        assert_eq!(
            receipt["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| row["effect"].as_str().unwrap())
                .collect::<Vec<_>>(),
            effects
        );
        assert!(
            request
                .recv_timeout(WAIT)
                .unwrap()
                .starts_with("GET /$namespaceinfo")
        );
        let target = request.recv_timeout(WAIT).unwrap();
        assert_eq!(
            target
                .split_ascii_whitespace()
                .nth(1)
                .unwrap()
                .split('?')
                .next(),
            Some("/orders")
        );
        assert_eq!(task.join().unwrap(), attempts);
    }
}
