use std::sync::Arc;
use std::time::Duration;

use azservicebus::authorization::AzureNamedKeyCredential;
use azservicebus::{
    ServiceBusClient, ServiceBusClientOptions, ServiceBusMessage, ServiceBusReceiverOptions,
    ServiceBusSenderOptions,
};
use fe2o3_amqp_types::primitives::SimpleValue;
use sift_backend::{Command, Disposition, EntityPath, Event, MessageSource, ReceiveMode};
use sift_core::config::NamespaceProfile;
use sift_core::connection::NamespaceConnection;
use sift_core::secrets::SecretString;
use sift_mgmt::{ManagementClient, QueueProperties};

use super::recv_until;

#[allow(clippy::too_many_lines)] // linear end-to-end scenario
pub(super) fn resubmit_preserves_typed_application_properties(connection_string: &str) {
    let conn = NamespaceConnection::parse(connection_string).expect("Floci connection");
    assert!(conn.use_development_emulator);
    let mgmt = ManagementClient::new(&conn).expect("management client");
    let queue = format!("sift-test-typed-{}", uuid::Uuid::new_v4());
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let mut client = rt.block_on(async {
        mgmt.create_queue(&QueueProperties {
            name: queue.clone(),
            ..QueueProperties::default()
        })
        .await
        .expect("create scratch queue");
        let mut client = ServiceBusClient::unsecured()
            .new_from_named_key_credential(
                format!("127.0.0.1:{}", conn.endpoint.port().expect("broker port")),
                AzureNamedKeyCredential::new("RootManageSharedAccessKey", "devkey"),
                ServiceBusClientOptions::default(),
            )
            .await
            .expect("connect seed client");
        let mut sender = client
            .create_sender(&queue, ServiceBusSenderOptions::default())
            .await
            .expect("seed sender");
        let mut message = ServiceBusMessage::new(vec![0, 255, 76]);
        message.set_message_id("original").expect("message id");
        let props = message.application_properties_mut().get_or_insert_default();
        props.0.insert("attempt".to_owned(), SimpleValue::Int(3));
        props.0.insert("retry".to_owned(), SimpleValue::Bool(true));
        sender
            .send_message(message)
            .await
            .expect("send typed message");
        sender.dispose().await.expect("close seed sender");
        client
    });

    let (backend, events) = sift_backend::spawn(Arc::new(|| {}));
    let profile = NamespaceProfile::new_connection_string("resubmit-wire-test".into());
    let ns = profile.id;
    backend.send(Command::Connect {
        req: backend.next_request(),
        profile,
        secret: SecretString::from(connection_string),
    });
    recv_until(&events, |e| match e {
        Event::Connected { result, .. } => Some(result.expect("Sift connects")),
        _ => None,
    });
    let target = EntityPath::Queue(queue.clone());
    let main = MessageSource {
        entity: target.clone(),
        dead_letter: false,
    };
    backend.send(Command::ReceiveMessages {
        req: backend.next_request(),
        ns,
        source: main.clone(),
        mode: ReceiveMode::PeekLock,
        count: 1,
    });
    let rows = recv_until(&events, |e| match e {
        Event::Messages { result, .. } => Some(result.expect("receive typed seed")),
        _ => None,
    });
    backend.send(Command::SettleMessage {
        req: backend.next_request(),
        ns,
        source: main,
        lock_token: rows[0].lock_token.clone().expect("seed lock"),
        disposition: Disposition::DeadLetter {
            reason: Some("test seed".into()),
            description: None,
        },
    });
    recv_until(&events, |e| match e {
        Event::Settled { result, .. } => {
            result.expect("dead-letter typed seed");
            Some(())
        }
        _ => None,
    });
    let dlq = MessageSource {
        entity: target.clone(),
        dead_letter: true,
    };
    backend.send(Command::StartResubmit {
        op: backend.next_op(),
        ns,
        source: dlq.clone(),
        target,
    });
    let summary = recv_until(&events, |e| match e {
        Event::OpFinished {
            result, cancelled, ..
        } => {
            assert!(!cancelled, "resubmit finished normally");
            Some(result.expect("Sift resubmits"))
        }
        _ => None,
    });
    assert_eq!(summary.processed, 1);
    backend.send(Command::PeekMessages {
        req: backend.next_request(),
        ns,
        source: dlq,
        from_seq: None,
        count: 1,
    });
    let remaining = recv_until(&events, |e| match e {
        Event::Messages { result, .. } => Some(result.expect("peek DLQ after resubmit")),
        _ => None,
    });
    assert!(remaining.is_empty(), "the source was completed");

    backend.send(Command::Shutdown);
    rt.block_on(async {
        let mut receiver = client
            .create_receiver_for_queue(&queue, ServiceBusReceiverOptions::default())
            .await
            .expect("verification receiver");
        let relayed = receiver
            .receive_message_with_max_wait_time(Duration::from_secs(5))
            .await
            .expect("receive resubmission")
            .expect("resubmission delivered");
        let props = relayed
            .application_properties()
            .expect("relayed properties");
        assert_eq!(props.0.get("attempt"), Some(&SimpleValue::Int(3)));
        assert_eq!(props.0.get("retry"), Some(&SimpleValue::Bool(true)));
        assert_eq!(relayed.body().expect("data body"), &[0, 255, 76]);
        let id = relayed.message_id().expect("fresh message ID");
        assert_ne!(id.as_ref(), "original");
        assert!(relayed.dead_letter_reason().is_none());
        receiver.dispose().await.expect("close receiver");
        client.dispose().await.expect("close seed client");
        mgmt.delete_queue(&queue)
            .await
            .expect("delete scratch queue");
    });
    eprintln!("typed resubmit round trip OK on '{queue}'");
}
