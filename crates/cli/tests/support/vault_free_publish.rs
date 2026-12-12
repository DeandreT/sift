use std::io::{ErrorKind, Write as _};
use std::net::{SocketAddr, TcpListener};
use std::process::{Output, Stdio};

use fe2o3_amqp::acceptor::{ConnectionAcceptor, SaslAnonymousMechanism, SessionAcceptor};
use fe2o3_amqp::types::messaging::{Body, MessageId};
use fe2o3_amqp::types::primitives::{SimpleValue, Value};
use sift_core::sas;
use time::{Duration, OffsetDateTime};

use super::peek_peer::{NS, authorize_with_token, replies, requests};
use super::publish_peer::QUEUE;
use super::{AppConfig, NamespaceConnection, NamespaceProfile, ProfileEnvironment, SECRET};
use super::{SecretString, WAIT, executable, serve_http, value};

pub(super) const TEMPLATE: &str = r#"{
    "format":"sift-message","version":3,
    "body":{"encoding":"base64","data":"AP+A"},
    "message_id":"9007199254740993",
    "application_properties":[{"name":"flag","value":{"type":"bool","value":true}}]
}"#;

pub(super) struct ProcessFixture {
    dir: tempfile::TempDir,
}

impl ProcessFixture {
    pub(super) fn new(connection_string: &str, template: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut profile = NamespaceProfile::new_connection_string("Fixture".into());
        profile.endpoint = Some(
            NamespaceConnection::parse(connection_string)
                .unwrap()
                .endpoint,
        );
        profile.environment = Some(ProfileEnvironment::Prod);
        let mut config = AppConfig::default();
        config.profiles.push(profile);
        config.save_to(&dir.path().join("config.toml")).unwrap();
        std::fs::write(dir.path().join("message.json"), template).unwrap();
        Self { dir }
    }

    fn send(&self, args: &[&str], credential: Option<&str>) -> Output {
        let args = [
            &[
                "message",
                "send",
                "--queue",
                "orders",
                "--file",
                "message.json",
            ][..],
            args,
        ]
        .concat();
        self.run(&args, credential)
    }

    pub(super) fn run(&self, args: &[&str], credential: Option<&str>) -> Output {
        let mut command = executable::command();
        command
            .args(args)
            .args(["--profile", "Fixture", "--emulator-connection-string-stdin"])
            .env("SIFT_CONFIG_DIR", self.dir.path())
            .env("DBUS_SESSION_BUS_ADDRESS", "tcp:host=invalid,port=1")
            .env_remove("SIFT_CLI_TEST_PRIVATE_VAULT")
            .current_dir(self.dir.path())
            .stdin(if credential.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().unwrap();
        if let Some(credential) = credential {
            child
                .stdin
                .take()
                .unwrap()
                .write_all(credential.as_bytes())
                .unwrap();
        }
        child.wait_with_output().unwrap()
    }
}

pub(super) fn assert_no_connection(listener: &TcpListener) {
    listener.set_nonblocking(true).unwrap();
    assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    listener.set_nonblocking(false).unwrap();
}

pub(super) fn loopback_credential(amqp: SocketAddr, management: SocketAddr) -> (String, String) {
    let token = sas::generate(
        &format!("sb://{amqp}/"),
        "dev",
        &SecretString::from(SECRET),
        OffsetDateTime::now_utc() + Duration::minutes(20),
    )
    .value;
    let credential = format!(
        "Endpoint=sb://{amqp};SharedAccessSignature={token};\
         UseDevelopmentEmulator=true;ManagementEndpoint=http://{management}/"
    );
    (credential, token)
}

async fn accept_one(listener: tokio::net::TcpListener, address: SocketAddr, token: &str) {
    let (stream, _) = listener.accept().await.unwrap();
    let mut connection = ConnectionAcceptor::builder()
        .container_id("sift-cli-vault-free-fixture")
        .sasl_acceptor(SaslAnonymousMechanism::new())
        .build()
        .accept(stream)
        .await
        .unwrap();
    let mut session = SessionAcceptor::new()
        .accept(&mut connection)
        .await
        .unwrap();
    let mut auth = requests(&mut session, "$cbs").await;
    let mut response = replies(&mut session, "$cbs").await;
    let target = format!("amqp://{address}/orders");
    authorize_with_token(&mut auth, &mut response, &target, Some(token)).await;
    let mut destination = requests(&mut session, &target).await;
    authorize_with_token(
        &mut auth,
        &mut response,
        &format!("{target}/$management"),
        Some(token),
    )
    .await;
    let _management = requests(&mut session, "orders/$management").await;
    let _replies = replies(&mut session, "orders/$management").await;
    let delivery = destination.recv::<Body<Value>>().await.unwrap();
    let Body::Data(data) = delivery.body() else {
        panic!("expected binary body")
    };
    assert_eq!(data[0].0.as_ref(), &[0, 255, 128]);
    assert_eq!(
        delivery.message().properties.as_ref().unwrap().message_id,
        Some(MessageId::String("9007199254740993".into()))
    );
    assert_eq!(
        delivery
            .message()
            .application_properties
            .as_ref()
            .unwrap()
            .get("flag"),
        Some(&SimpleValue::Bool(true))
    );
    destination.accept(&delivery).await.unwrap();
    // The client disposes the links after returning its receipt; no second delivery may follow.
    if let Ok(Ok(_)) = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        destination.recv::<Body<Value>>(),
    )
    .await
    {
        panic!("expected exactly one accepted transfer");
    }
}

#[test]
fn loopback_vault_free_publish_uses_the_extracted_cli() {
    let http = TcpListener::bind("127.0.0.1:0").unwrap();
    let amqp = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = amqp.local_addr().unwrap();
    let (credential, token) = loopback_credential(address, http.local_addr().unwrap());
    let fixture = ProcessFixture::new(&credential, TEMPLATE);
    let apply = ["--apply", "--confirm-destination", "orders"];
    assert_eq!(
        value(&fixture.send(&[], None), 0)["items"][0]["effect"],
        "preview"
    );
    assert_eq!(
        value(&fixture.send(&["--apply"], None), 3)["items"][0]["effect"],
        "not_sent"
    );
    assert_eq!(
        value(
            &fixture.send(&["--apply", "--confirm-destination", "other"], None),
            3
        )["items"][0]["effect"],
        "not_sent"
    );
    let wrong_endpoint = credential.replace(
        &format!("Endpoint=sb://{address}"),
        "Endpoint=sb://127.0.0.1:1",
    );
    assert_eq!(
        value(&fixture.send(&apply, Some(&wrong_endpoint)), 3)["items"][0]["effect"],
        "not_sent"
    );
    let cloud_endpoint = credential.replace(
        &format!("Endpoint=sb://{address}"),
        "Endpoint=sb://invalid.servicebus.windows.net",
    );
    assert_eq!(
        value(&fixture.send(&apply, Some(&cloud_endpoint)), 2)["items"][0]["effect"],
        "not_sent"
    );
    for entity in ["wrong", "orders"] {
        let scoped = format!("{credential};EntityPath={entity}");
        assert_eq!(
            value(&fixture.send(&apply, Some(&scoped)), 3)["items"][0]["effect"],
            "not_sent"
        );
    }
    assert_no_connection(&http);
    assert_no_connection(&amqp);
    let requests = serve_http(
        http,
        [Some(("200 OK", NS)), Some(("200 OK", QUEUE))],
        Some(token.clone()),
    );
    amqp.set_nonblocking(true).unwrap();
    let server = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let listener = tokio::net::TcpListener::from_std(amqp).unwrap();
            tokio::time::timeout(WAIT, accept_one(listener, address, &token))
                .await
                .unwrap();
        });
    });
    let output = fixture.send(&apply, Some(&credential));
    assert!(!String::from_utf8_lossy(&output.stdout).contains("SharedAccessSignature"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("SharedAccessSignature"));
    assert_eq!(value(&output, 0)["items"][0]["effect"], "confirmed");
    assert!(
        requests
            .recv_timeout(WAIT)
            .unwrap()
            .starts_with("GET /$namespaceinfo?")
    );
    assert!(
        requests
            .recv_timeout(WAIT)
            .unwrap()
            .starts_with("GET /orders?")
    );
    server.join().unwrap();
}
