use std::time::Duration;

use fe2o3_amqp::Receiver;
use fe2o3_amqp::types::messaging::{Body, MessageId};
use fe2o3_amqp::types::primitives::{SimpleValue, Value as Amqp};
use serde_json::Value;
use tokio::net::TcpListener;
use tokio::sync::oneshot;

use super::replay_wire::{FIRST, Peer, offer_deliveries};
use super::vault_free_publish::TEMPLATE;
use super::wire_link::WireLink;
use super::{
    AppConfig, Fixture, KeyringStore, PROFILE, ProfileEnvironment, SECRET, SecretStore,
    SecretString, value, with_secret,
};

const ORDERS: &str = "orders";
const DEAD_LETTER: &str = "orders/$DeadLetterQueue";

#[test]
#[ignore = "requires a disposable native credential store; no Floci or live service"]
fn loopback_scoped_stateless_writes_use_only_the_saved_grant() {
    check_send("--queue", false);
    check_send("--topic", true);
    check_missing_grant();
    check_subscription_cannot_publish_to_parent();
    check_rejected_resubmit();
}

fn run(fixture: &Fixture, args: &[&str], exit: i32) -> Value {
    let args = [
        &["message", "--timeout-ms", "10000", "--output", "json"][..],
        args,
    ]
    .concat();
    let result = value(&fixture.command(&args).output().unwrap(), exit);
    assert_eq!(result["schema_version"], 1);
    result
}

pub(super) fn saved_fixture(peer: &Peer, entity: &str, is_topic: bool) -> (Fixture, SecretString) {
    let credential = format!("{};EntityPath={entity}", peer.secret());
    let mut fixture = Fixture::new_in_environment(&credential, Some(ProfileEnvironment::Prod));
    fixture.profile.sas_entity_is_topic = is_topic;
    let path = fixture.dir.path().join("config.toml");
    let mut config = AppConfig::load_from(&path).unwrap();
    config.profiles[0] = fixture.profile.clone();
    config.save_to(&path).unwrap();
    (fixture, SecretString::new(credential))
}

pub(super) fn save_binding(fixture: &mut Fixture, credential: &SecretString) {
    // Exercise the same journaled save as an operator, using the selected executable.
    let mut command = fixture.command(&[
        "profile",
        "update",
        "--secret-stdin",
        "--apply",
        "--confirm",
        PROFILE,
    ]);
    let output = with_secret(&mut command, credential.expose());
    assert_eq!(value(&output, 0)["command"], "profile.update");
    let config_path = fixture.dir.path().join("config.toml");
    fixture.profile = AppConfig::load_from(&config_path)
        .unwrap()
        .profiles
        .remove(0);
    fixture
        .keys
        .push(fixture.profile.sas_credential_binding_ref().unwrap());
}

fn write_template(fixture: &Fixture) -> std::path::PathBuf {
    let file = fixture.dir.path().join("message.json");
    std::fs::write(&file, TEMPLATE).unwrap();
    file
}

fn read_send(fixture: &Fixture, args: &[&str], exit: i32, effect: &str) {
    let receipt = run(fixture, args, exit);
    assert_eq!(receipt["command"], "message.send");
    assert_eq!(receipt["count"], 1);
    assert_eq!(receipt["items"][0]["effect"], effect);
    let entity = &receipt["items"][0]["destination"]["entity"];
    let kind = args[1].trim_start_matches("--");
    assert_eq!(entity["kind"], kind);
    assert_eq!(entity[kind], args[2]);
    if exit == 3 {
        assert_eq!(receipt["error"]["kind"], "authorization");
    }
}

fn check_send(kind: &str, is_topic: bool) {
    let peer = Peer::bind();
    let (mut fixture, credential) = saved_fixture(&peer, ORDERS, is_topic);
    let file = write_template(&fixture);
    let file = file.to_str().unwrap();
    let preview = ["send", kind, ORDERS, "--file", file];
    let apply = [
        "send",
        kind,
        ORDERS,
        "--file",
        file,
        "--apply",
        "--confirm-destination",
        ORDERS,
    ];
    read_send(&fixture, &preview, 0, "preview");
    read_send(&fixture, &apply, 3, "not_sent"); // Legacy credential has no binding.
    save_binding(&mut fixture, &credential);
    read_send(&fixture, &preview, 0, "preview");
    let path = fixture.dir.path().join("config.toml");
    AppConfig::update_at(&path, |_| -> Result<(), sift_core::config::ConfigError> {
        let receipt = run(&fixture, &apply, 4);
        assert_eq!(receipt["error"]["kind"], "conflict");
        assert_eq!(receipt["items"][0]["effect"], "not_sent");
        Ok(())
    })
    .unwrap();
    read_send(&fixture, &apply[..6], 3, "not_sent"); // Production confirmation missing.
    read_send(
        &fixture,
        &[
            "send",
            kind,
            "other",
            "--file",
            file,
            "--apply",
            "--confirm-destination",
            "other",
        ],
        3,
        "not_sent",
    );
    let other_kind = if is_topic { "--queue" } else { "--topic" };
    let mut wrong_kind = apply;
    wrong_kind[1] = other_kind;
    read_send(&fixture, &wrong_kind, 3, "not_sent");
    let key = fixture.profile.secret_ref().unwrap();
    for changed in [
        credential
            .expose()
            .replace(SECRET, "rotated-cli-secret-canary"),
        format!("{} ", credential.expose()),
    ] {
        KeyringStore.set(&key, &SecretString::new(changed)).unwrap();
        read_send(&fixture, &apply, 3, "not_sent");
    }
    let unscoped = credential
        .expose()
        .strip_suffix(";EntityPath=orders")
        .unwrap();
    KeyringStore
        .set(&key, &SecretString::from(unscoped))
        .unwrap();
    read_send(&fixture, &apply, 3, "not_sent"); // Stale entry must not acquire namespace access.
    KeyringStore.set(&key, &credential).unwrap();
    KeyringStore
        .delete(&fixture.profile.sas_credential_binding_ref().unwrap())
        .unwrap();
    read_send(&fixture, &apply, 3, "not_sent");
    save_binding(&mut fixture, &credential);
    peer.assert_no_connections();
    confirm_single_transfer(&peer, &fixture, &apply, is_topic);
}

fn confirm_single_transfer(peer: &Peer, fixture: &Fixture, apply: &[&str], is_topic: bool) {
    let task = peer.spawn(async move |socket| {
        let (mut probe, mut link) = sender_probe(&socket, is_topic).await;
        let ((), ()) = tokio::join!(assert_no_transfer(&mut link.deliveries), async {
            let mut writer = WireLink::accept(&socket).await;
            writer.use_scope(ORDERS);
            let mut publish = writer.accept_publisher(ORDERS).await;
            let delivery = publish.deliveries.recv::<Body<Amqp>>().await.unwrap();
            let Body::Data(data) = delivery.body() else {
                panic!("expected binary data")
            };
            assert_eq!(data.len(), 1);
            assert_eq!(data[0].0.as_ref(), &[0, 255, 128]);
            let message = delivery.message();
            assert_eq!(
                message.properties.as_ref().unwrap().message_id,
                Some(MessageId::String("9007199254740993".into()))
            );
            assert_eq!(
                message.application_properties.as_ref().unwrap().get("flag"),
                Some(&SimpleValue::Bool(true))
            );
            publish.deliveries.accept(&delivery).await.unwrap();
            assert_no_transfer(&mut publish.deliveries).await;
        },);
        probe.assert_no_attach().await;
    });
    read_send(fixture, apply, 0, "confirmed");
    task.join().unwrap();
    peer.assert_no_connections(); // Includes the untouched namespace HTTP listener.
}

async fn sender_probe(
    socket: &TcpListener,
    is_topic: bool,
) -> (WireLink, super::wire_link::EntityLink<Receiver>) {
    let mut wire = WireLink::accept(socket).await;
    wire.use_scope(ORDERS);
    if !is_topic {
        wire.refuse_scope(ORDERS, 401).await; // Queue has Send, not Listen.
    }
    let link = wire.accept_publisher(ORDERS).await;
    (wire, link)
}

async fn assert_no_transfer(receiver: &mut Receiver) {
    assert!(
        !matches!(
            tokio::time::timeout(Duration::from_secs(2), receiver.recv::<Body<Amqp>>()).await,
            Ok(Ok(_))
        ),
        "unexpected extra message transfer"
    );
}

fn check_missing_grant() {
    let peer = Peer::bind();
    let (mut fixture, credential) = saved_fixture(&peer, ORDERS, true);
    save_binding(&mut fixture, &credential);
    let path = write_template(&fixture);
    let task = peer.spawn(async move |socket| {
        let mut wire = WireLink::accept(&socket).await;
        wire.use_scope(ORDERS);
        wire.refuse_scope(ORDERS, 403).await;
        wire.assert_no_attach().await;
    });
    read_send(
        &fixture,
        &[
            "send",
            "--topic",
            ORDERS,
            "--file",
            path.to_str().unwrap(),
            "--apply",
            "--confirm-destination",
            ORDERS,
        ],
        3,
        "not_sent",
    );
    task.join().unwrap();
    peer.assert_no_connections();
}

fn check_subscription_cannot_publish_to_parent() {
    let peer = Peer::bind();
    let (mut fixture, credential) = saved_fixture(&peer, "orders/Subscriptions/billing", false);
    save_binding(&mut fixture, &credential);
    let file = write_template(&fixture);
    read_send(
        &fixture,
        &[
            "send",
            "--topic",
            ORDERS,
            "--file",
            file.to_str().unwrap(),
            "--apply",
            "--confirm-destination",
            ORDERS,
        ],
        3,
        "not_sent",
    );
    let result = run(
        &fixture,
        &[
            "resubmit-all",
            "--topic",
            ORDERS,
            "--subscription",
            "billing",
            "--limit",
            "1",
            "--apply",
            "--confirm-source",
            "billing",
            "--confirm-destination",
            ORDERS,
        ],
        3,
    );
    assert_eq!(result["command"], "message.resubmit-all");
    assert_eq!(result["error"]["kind"], "authorization");
    peer.assert_no_connections();
}

fn check_rejected_resubmit() {
    let peer = Peer::bind();
    let (mut fixture, credential) = saved_fixture(&peer, ORDERS, false);
    save_binding(&mut fixture, &credential);
    let explicit = [
        "replay",
        "--queue",
        ORDERS,
        "--to-queue",
        ORDERS,
        "--mode",
        "move",
        "--drain",
        "--limit",
        "1",
        "--apply",
        "--confirm-source",
        ORDERS,
        "--confirm-destination",
        ORDERS,
    ];
    assert_eq!(
        run(&fixture, &explicit, 3)["error"]["kind"],
        "authorization"
    );
    peer.assert_no_connections();
    let (exited, done) = oneshot::channel();
    let task = peer.spawn(async move |socket| {
        let mut probe = WireLink::accept(&socket).await;
        probe.use_scope(ORDERS);
        let _listen = probe.accept_reader(ORDERS).await;
        let mut writer = WireLink::accept(&socket).await;
        writer.use_scope(ORDERS);
        let mut destination = writer.accept_publisher(ORDERS).await;
        let mut reader = WireLink::accept(&socket).await;
        reader.use_scope(ORDERS);
        let source = reader.accept_reader(DEAD_LETTER).await;
        let (completed, ()) = tokio::join!(offer_deliveries(source, 1, false, done), async {
            use fe2o3_amqp::types::definitions::{AmqpError, Error};

            let transfer = destination.deliveries.recv::<Body<Amqp>>().await.unwrap();
            let Body::Data(data) = transfer.body() else {
                panic!("expected replay binary data")
            };
            assert_eq!(data.len(), 1);
            assert_eq!(data[0].0.as_ref(), &[0, 0, 255]);
            destination
                .deliveries
                .reject(
                    &transfer,
                    Error::new(AmqpError::ResourceLimitExceeded, Some(SECRET.into()), None),
                )
                .await
                .unwrap();
            assert_no_transfer(&mut destination.deliveries).await;
        },);
        completed
    });
    let receipt = run(
        &fixture,
        &[
            "resubmit-all",
            "--queue",
            ORDERS,
            "--limit",
            "1",
            "--apply",
            "--confirm-source",
            ORDERS,
            "--confirm-destination",
            ORDERS,
        ],
        4,
    );
    let _ = exited.send(());
    assert_eq!(task.join().unwrap(), [] as [i64; 0]);
    assert_eq!(receipt["command"], "message.resubmit-all");
    assert_eq!(receipt["count"], 1);
    assert_eq!(receipt["items"][0]["sequence_number"], FIRST.to_string());
    assert_eq!(receipt["items"][0]["effect"], "not_sent");
    assert_eq!(receipt["items"][0]["source_effect"], "untouched");
    peer.assert_no_connections();
}
