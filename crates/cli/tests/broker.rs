#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used)] // Test fixtures fail at the assertion site.

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{SocketAddr, TcpListener};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Once, mpsc};
use std::time::{Duration, Instant};

use serde_json::Value;
use sift_backend::{Command as BrokerCommand, EntityPath, Event};
use sift_core::config::{AppConfig, NamespaceProfile};
use sift_core::connection::NamespaceConnection;
use sift_core::message::{OutboundMessage, PropertyValue};
use sift_core::secrets::{KeyringStore, SecretKind, SecretRef, SecretStore, SecretString};
use sift_mgmt::{ManagementClient, QueueProperties};

const WAIT: Duration = Duration::from_secs(20);
const PROFILE: &str = "Sift CLI fixture";
const SECRET: &str = "cli-secret-canary";
static INITIALIZE_VAULT: Once = Once::new();

#[path = "support/peek_peer.rs"]
mod peek_peer;

struct Fixture {
    dir: tempfile::TempDir,
    key: SecretRef,
    profile: NamespaceProfile,
}

impl Fixture {
    fn new(secret: &str) -> Self {
        assert_eq!(
            std::env::var("SIFT_CLI_TEST_PRIVATE_VAULT").as_deref(),
            Ok("1"),
            "run inside the documented private Secret Service session",
        );
        let dir = tempfile::tempdir().unwrap();
        let profile = NamespaceProfile::new_connection_string(PROFILE.into());
        let mut config = AppConfig::default();
        config.profiles.push(profile.clone());
        config
            .save_to(&dir.path().join("config.toml"))
            .expect("save isolated profiles");
        let key = SecretRef::new(profile.id, SecretKind::ConnectionString);
        // keyring's default store is initialized process-wide by the first
        // entry lookup. Complete that lookup before concurrent fixtures.
        INITIALIZE_VAULT.call_once(|| assert!(KeyringStore.get(&key).unwrap().is_none()));
        KeyringStore.set(&key, &SecretString::from(secret)).unwrap();
        Self { dir, key, profile }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_sift-cli"));
        command
            .args(args)
            .args(["--profile", PROFILE])
            .env("SIFT_CONFIG_DIR", self.dir.path())
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .env("NO_PROXY", "127.0.0.1,localhost")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = KeyringStore.delete(&self.key);
    }
}

fn value(output: &Output, expected_exit: i32) -> Value {
    assert_eq!(
        output.status.code(),
        Some(expected_exit),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = std::str::from_utf8(&output.stdout).unwrap();
    let stderr = std::str::from_utf8(&output.stderr).unwrap();
    assert!(!stdout.contains(SECRET) && !stderr.contains(SECRET));
    if expected_exit == 0 {
        assert!(stderr.is_empty(), "{stderr}");
    }
    serde_json::from_str(stdout).expect("CLI JSON response")
}

fn loopback_secret(addr: SocketAddr) -> String {
    format!(
        "Endpoint=sb://127.0.0.1:1;SharedAccessKeyName=dev;SharedAccessKey={SECRET};\
         UseDevelopmentEmulator=true;ManagementEndpoint=http://{addr}/"
    )
}

fn http_fixture(
    reply: Option<(&'static str, &'static str)>,
) -> (SocketAddr, mpsc::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (send, ready) = mpsc::channel();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(WAIT)).unwrap();
        let mut headers = BufReader::new(&stream);
        let mut request = String::new();
        headers.read_line(&mut request).unwrap();
        loop {
            let mut line = String::new();
            if headers.read_line(&mut line).unwrap() == 0 || line.trim().is_empty() {
                break;
            }
        }
        send.send(request).unwrap();
        if let Some((status, body)) = reply {
            write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        } else {
            // Expose a stall long enough to require the CLI's cancellation
            // path; keep it bounded if the subprocess fails to close.
            let _ = stream.read(&mut [0]);
        }
    });
    (addr, ready)
}

#[test]
#[ignore = "requires an isolated, unlocked Secret Service session; see docs/cli.md"]
fn loopback_denial_deadline_and_cancellation_use_real_processes() {
    for status in ["401 Unauthorized", "403 Forbidden"] {
        let (addr, ready) = http_fixture(Some((status, SECRET)));
        let fixture = Fixture::new(&loopback_secret(addr));
        let output = fixture.command(&["entity", "list"]).output().unwrap();
        let result = value(&output, 3);
        assert_eq!(result["error"]["kind"], "authorization");
        assert!(
            ready
                .recv_timeout(WAIT)
                .unwrap()
                .starts_with("GET /$namespaceinfo")
        );
    }

    let (addr, ready) = http_fixture(None);
    let fixture = Fixture::new(&loopback_secret(addr));
    let start = Instant::now();
    let output = fixture
        .command(&["entity", "list", "--timeout-ms", "1500"])
        .output()
        .unwrap();
    assert_eq!(value(&output, 5)["error"]["kind"], "timeout");
    assert!(
        ready.recv_timeout(WAIT).is_ok(),
        "the HTTP request was dispatched"
    );
    assert!(start.elapsed() < Duration::from_secs(6));

    let (addr, ready) = http_fixture(None);
    let fixture = Fixture::new(&loopback_secret(addr));
    let child = fixture
        .command(&["entity", "list", "--timeout-ms", "20000"])
        .spawn()
        .unwrap();
    ready
        .recv_timeout(WAIT)
        .expect("connection probe is in flight");
    assert!(
        Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    let start = Instant::now();
    assert_eq!(
        value(&child.wait_with_output().unwrap(), 130)["error"]["kind"],
        "cancelled"
    );
    assert!(start.elapsed() < Duration::from_secs(6));
}

#[test]
#[ignore = "requires an isolated, unlocked Secret Service session; see docs/cli.md"]
fn loopback_scoped_profile_rejects_unrelated_targets_before_connecting() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let fixture = Fixture::new(&format!(
        "{};EntityPath=orders",
        loopback_secret(listener.local_addr().unwrap())
    ));
    for args in [
        vec!["entity", "list"],
        vec!["entity", "get", "--queue", "orders"],
        vec!["message", "peek", "--queue", "Orders", "--limit", "1"],
        vec!["message", "peek", "--queue", "outside", "--limit", "1"],
    ] {
        let output = fixture.command(&args).output().unwrap();
        assert_eq!(value(&output, 3)["error"]["kind"], "authorization");
    }
    listener.set_nonblocking(true).unwrap();
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock,
        "scoped rejection must not probe management",
    );
}

fn peek_scoped_queue_without_namespace_management(secret: &str, queue: &str) {
    let management = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = management.local_addr().unwrap();
    let fixture = Fixture::new(&format!(
        "{secret};EntityPath={queue};ManagementEndpoint=http://{endpoint}/"
    ));
    let output = fixture
        .command(&["message", "peek", "--queue", queue, "--limit", "1"])
        .output()
        .unwrap();
    let result = value(&output, 0);
    assert_eq!(result["count"], 1);
    assert_eq!(result["items"][0]["message_id"], "binary fixture");
    assert!(result["items"][0].get("payload").is_none());
    management.set_nonblocking(true).unwrap();
    assert_eq!(
        management.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock,
        "scoped connect and Peek must not send a namespace management request",
    );
}

#[test]
#[ignore = "requires an isolated, unlocked Secret Service session and disposable Floci"]
#[allow(clippy::too_many_lines)] // One ordered process workflow against a scratch queue.
fn floci_peek_is_bounded_and_preserves_payload_and_values() {
    let secret =
        std::env::var("SIFT_TEST_FLOCI_CONNECTION_STRING").expect("run scripts/with-floci.sh");
    let parsed = NamespaceConnection::parse(&secret).expect("valid disposable broker endpoint");
    assert!(
        parsed.use_development_emulator,
        "only use a loopback emulator"
    );
    let fixture = Fixture::new(&secret);

    let mgmt = ManagementClient::new(&parsed).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let queue = format!("sift-test-cli-{}", fixture.profile.id.simple());
    runtime
        .block_on(mgmt.create_queue(&QueueProperties {
            name: queue.clone(),
            ..QueueProperties::default()
        }))
        .expect("create scratch queue");
    let (backend, events) = sift_backend::spawn(Arc::new(|| {}));
    let ns = fixture.profile.id;
    let connect = backend.next_request();
    backend.send(BrokerCommand::Connect {
        req: connect,
        profile: fixture.profile.clone(),
        secret: SecretString::from(secret.as_str()),
    });
    assert!(matches!(events.recv_timeout(WAIT).unwrap(),
        Event::Connected { req, ns: actual, result: Ok(_) } if req == connect && actual == ns));
    let send = backend.next_request();
    backend.send(BrokerCommand::SendMessages {
        req: send,
        ns,
        target: EntityPath::Queue(queue.clone()),
        messages: vec![
            OutboundMessage {
                raw_bytes: Some(vec![0x00, 0xff, 0x10, 0x80]),
                message_id: Some("binary fixture".into()),
                application_properties: vec![
                    ("long".into(), PropertyValue::Long(9_007_199_254_740_993)),
                    ("bool".into(), PropertyValue::Bool(true)),
                    ("text".into(), PropertyValue::String("true".into())),
                ],
                ..OutboundMessage::default()
            },
            OutboundMessage {
                body: "second fixture".into(),
                ..OutboundMessage::default()
            },
        ],
    });
    assert!(matches!(events.recv_timeout(WAIT).unwrap(),
        Event::Sent { req, ns: actual, result: Ok(_), .. } if req == send && actual == ns));
    backend.send(BrokerCommand::Shutdown);

    let entity = fixture
        .command(&["entity", "get", "--queue", &queue])
        .output()
        .unwrap();
    assert_eq!(value(&entity, 0)["items"][0]["queue"], queue);
    let entities = fixture.command(&["entity", "list"]).output().unwrap();
    assert!(
        value(&entities, 0)["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["queue"] == queue)
    );
    let mut args = vec!["message", "peek", "--queue", &queue, "--limit", "1"];
    let metadata = fixture.command(&args).output().unwrap();
    let first = value(&metadata, 0);
    assert_eq!(first["count"], 1);
    let row = &first["items"][0];
    assert_eq!(row["message_id"], "binary fixture");
    assert_eq!(row["body_size_bytes"], 4);
    assert!(row.get("payload").is_none());
    let seq = row["sequence_number"]
        .as_str()
        .unwrap()
        .parse::<i64>()
        .unwrap();
    assert!(
        row["application_properties"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!({
                "name": "long", "value": {"type": "long", "value": "9007199254740993"},
            }))
    );

    args.push("--include-payload");
    let body = fixture.command(&args).output().unwrap();
    assert_eq!(value(&body, 0)["items"][0]["payload"]["data"], "AP8QgA==");
    let next = (seq + 1).to_string();
    args.extend(["--from-sequence", &next]);
    let advanced = fixture.command(&args).output().unwrap();
    let next_page = value(&advanced, 0);
    assert_eq!(next_page["count"], 1);
    assert_eq!(
        next_page["items"][0]["payload"]["data"],
        "c2Vjb25kIGZpeHR1cmU="
    );

    let empty_dlq = fixture
        .command(&[
            "message",
            "peek",
            "--queue",
            &queue,
            "--source",
            "dead-letter",
            "--limit",
            "1",
            "--output",
            "jsonl",
        ])
        .output()
        .unwrap();
    let terminal = value(&empty_dlq, 0);
    assert_eq!(terminal["type"], "status");
    assert_eq!(terminal["count"], 0);
    peek_scoped_queue_without_namespace_management(&secret, &queue);
    runtime
        .block_on(mgmt.delete_queue(&queue))
        .expect("remove scratch queue");
}
