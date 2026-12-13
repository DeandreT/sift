#![cfg(any(target_os = "linux", windows))]
#![allow(clippy::unwrap_used)] // Test fixtures fail at the assertion site.

#[path = "support/lock_session.rs"]
mod lock_session;

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{SocketAddr, TcpListener};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Once, mpsc};
use std::time::{Duration, Instant};

use peek_peer::NS;
use serde_json::{Value, json};
use sift_backend::{
    Command as BrokerCommand, Disposition, EntityPath, Event, HeldDelivery, LockAction,
    LockOutcome, MessageSource, ReceiveMode,
};
use sift_core::config::{AppConfig, ConfigError, NamespaceProfile, ProfileEnvironment};
use sift_core::connection::NamespaceConnection;
use sift_core::message::{OutboundMessage, PropertyValue};
use sift_core::secrets::{KeyringStore, SecretKind, SecretRef, SecretStore, SecretString};
use sift_mgmt::{ManagementClient, QueueProperties};

const WAIT: Duration = Duration::from_secs(20);
const PROFILE: &str = "Sift CLI fixture";
const SECRET: &str = "cli-secret-canary";
static INITIALIZE_VAULT: Once = Once::new();

#[path = "support/dashboard.rs"]
mod dashboard;
#[path = "support/executable.rs"]
mod executable;
#[path = "support/peek_peer.rs"]
mod peek_peer;
#[path = "support/publish_peer.rs"]
mod publish_peer;
#[path = "support/replay_receipt_review.rs"]
mod replay_receipt_review;
#[path = "support/replay_wire.rs"]
mod replay_wire;
#[path = "support/rule_peer.rs"]
mod rule_peer;
#[path = "support/scoped_writes.rs"]
mod scoped_writes;
#[path = "support/stateless.rs"]
mod stateless;
#[path = "support/stateless_wire.rs"]
mod stateless_wire;
#[path = "support/vault_free_publish.rs"]
mod vault_free_publish;
#[path = "support/wire_link.rs"]
mod wire_link;

#[path = "support/topology_peer.rs"]
mod topology_peer;

struct Fixture {
    dir: tempfile::TempDir,
    keys: Vec<SecretRef>,
    profile: NamespaceProfile,
}

impl Fixture {
    fn new(secret: &str) -> Self {
        Self::new_in_environment(secret, None)
    }

    fn new_in_environment(secret: &str, environment: Option<ProfileEnvironment>) -> Self {
        assert_eq!(
            std::env::var("SIFT_CLI_TEST_PRIVATE_VAULT").as_deref(),
            Ok("1"),
            "run with the documented isolated synthetic credentials",
        );
        let dir = tempfile::tempdir().unwrap();
        let mut profile = NamespaceProfile::new_connection_string(PROFILE.into());
        profile.environment = environment;
        let connection = NamespaceConnection::parse(secret).unwrap();
        profile.management_endpoint = connection
            .use_development_emulator
            .then(|| connection.https_base());
        profile.endpoint = Some(connection.endpoint);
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
        Self {
            dir,
            keys: vec![key],
            profile,
        }
    }

    fn add_peer(&mut self, name: &str, secret: &str) {
        self.add_peer_in_environment(name, secret, None);
    }

    fn add_peer_in_environment(
        &mut self,
        name: &str,
        secret: &str,
        environment: Option<ProfileEnvironment>,
    ) {
        let path = self.dir.path().join("config.toml");
        let mut config = AppConfig::load_from(&path).unwrap();
        let mut profile = NamespaceProfile::new_connection_string(name.into());
        profile.environment = environment;
        profile.endpoint = Some(NamespaceConnection::parse(secret).unwrap().endpoint);
        let key = SecretRef::new(profile.id, SecretKind::ConnectionString);
        KeyringStore.set(&key, &SecretString::from(secret)).unwrap();
        self.keys.push(key);
        config.profiles.push(profile);
        config.save_to(&path).unwrap();
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = self.command_with_config(args);
        command.args(["--profile", PROFILE]);
        command
    }

    fn command_with_config(&self, args: &[&str]) -> Command {
        let mut command = executable::command();
        command
            .args(args)
            .env("SIFT_CONFIG_DIR", self.dir.path())
            .env("NO_PROXY", "127.0.0.1,localhost")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for key in &self.keys {
            let _ = KeyringStore.delete(key);
        }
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
    http_responses([reply])
}

fn http_responses<const N: usize>(
    replies: [Option<(&'static str, &'static str)>; N],
) -> (SocketAddr, mpsc::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    (addr, serve_http(listener, replies, None))
}

fn serve_http<const N: usize>(
    listener: TcpListener,
    replies: [Option<(&'static str, &'static str)>; N],
    expected_authorization: Option<String>,
) -> mpsc::Receiver<String> {
    let (send, ready) = mpsc::channel();
    std::thread::spawn(move || {
        for reply in replies {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(WAIT)).unwrap();
            let mut headers = BufReader::new(&stream);
            let mut request = String::new();
            headers.read_line(&mut request).unwrap();
            let mut authorized = expected_authorization.is_none();
            loop {
                let mut line = String::new();
                if headers.read_line(&mut line).unwrap() == 0 || line.trim().is_empty() {
                    break;
                }
                if let Some(((name, token), expected)) =
                    line.split_once(':').zip(expected_authorization.as_ref())
                {
                    authorized |=
                        name.eq_ignore_ascii_case("authorization") && token.trim() == expected;
                }
            }
            assert!(
                authorized,
                "expected the fixture SAS token on the scoped REST request"
            );
            send.send(request).unwrap();
            if let Some((status, body)) = reply {
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            } else {
                // Stall until cancellation, the deadline, or the read timeout.
                let _ = stream.read(&mut [0]);
            }
        }
    });
    ready
}

#[test]
#[ignore = "requires the isolated credential fixture; see docs/cli.md"]
fn loopback_entity_list_and_get_use_exact_management_routes() {
    const QUEUE: &str = "dispatch-orders";
    const FEED: &str = "<feed><entry><title>dispatch-orders</title><content>\
        <QueueDescription/></content></entry></feed>";
    const ENTRY: &str = "<entry><title>dispatch-orders</title><content><QueueDescription>\
        <Status>SendDisabled</Status><RequiresSession>true</RequiresSession>\
        <MessageCount>7</MessageCount><SizeInBytes>1024</SizeInBytes>\
        </QueueDescription></content></entry>";
    const NAMESPACE_ROUTE: &str = "GET /$namespaceinfo?api-version=2021-05 HTTP/1.1";

    let (management, requests) = http_responses([
        Some(("200 OK", NS)),
        Some(("200 OK", FEED)),
        Some(("200 OK", NS)),
        Some(("200 OK", ENTRY)),
    ]);
    let fixture = Fixture::new(&loopback_secret(management));
    let listed = value(
        &fixture
            .command(&["entity", "list", "--kind", "queue"])
            .output()
            .unwrap(),
        0,
    );
    assert_eq!(listed["command"], "entity.list");
    assert_eq!(listed["count"], 1);
    let [listed_queue] = listed["items"].as_array().unwrap().as_slice() else {
        panic!("expected exactly one queue");
    };
    assert_eq!(listed_queue["kind"], "queue");
    assert_eq!(listed_queue["queue"], QUEUE);

    let fetched = value(
        &fixture
            .command(&["entity", "get", "--queue", QUEUE])
            .output()
            .unwrap(),
        0,
    );
    assert_eq!(fetched["command"], "entity.get");
    assert_eq!(fetched["count"], 1);
    let [queue] = fetched["items"].as_array().unwrap().as_slice() else {
        panic!("expected exactly one queue");
    };
    assert_eq!(queue["kind"], "queue");
    assert_eq!(queue["queue"], QUEUE);
    assert_eq!(queue["status"], "SendDisabled");
    assert_eq!(queue["requires_session"], true);
    assert_eq!(queue["runtime"]["message_count"], "7");
    assert_eq!(queue["runtime"]["size_bytes"], "1024");

    for route in [
        NAMESPACE_ROUTE,
        "GET /$Resources/queues?api-version=2021-05&%24skip=0&%24top=100 HTTP/1.1",
        NAMESPACE_ROUTE,
        "GET /dispatch-orders?api-version=2021-05 HTTP/1.1",
    ] {
        assert_eq!(requests.recv_timeout(WAIT).unwrap().trim_end(), route);
    }
}

#[test]
#[ignore = "requires the isolated credential fixture; see docs/cli.md"]
fn loopback_entity_list_and_get_preserve_missing_counts() {
    const FEED: &str = "<feed>\
        <entry><title>absent</title><content><QueueDescription/></content></entry>\
        <entry><title>zero</title><content><QueueDescription>\
        <MessageCount>0</MessageCount><SizeInBytes>0</SizeInBytes><CountDetails>\
        <ActiveMessageCount>0</ActiveMessageCount><DeadLetterMessageCount>0</DeadLetterMessageCount>\
        <ScheduledMessageCount>0</ScheduledMessageCount><TransferMessageCount>0</TransferMessageCount>\
        <TransferDeadLetterMessageCount>0</TransferDeadLetterMessageCount>\
        </CountDetails></QueueDescription></content></entry>\
        <entry><title>partial</title><content><QueueDescription>\
        <MessageCount>9</MessageCount><SizeInBytes>128</SizeInBytes><CountDetails>\
        <ActiveMessageCount>7</ActiveMessageCount><ScheduledMessageCount>0</ScheduledMessageCount>\
        <TransferMessageCount>0</TransferMessageCount>\
        <TransferDeadLetterMessageCount>0</TransferDeadLetterMessageCount>\
        </CountDetails></QueueDescription></content></entry></feed>";
    const TOPICS: &str = "<feed>\
        <entry><title>absent</title><content><TopicDescription/></content></entry>\
        <entry><title>zero</title><content><TopicDescription>\
        <SubscriptionCount>0</SubscriptionCount><SizeInBytes>0</SizeInBytes>\
        <CountDetails><ScheduledMessageCount>0</ScheduledMessageCount></CountDetails>\
        </TopicDescription></content></entry>\
        <entry><title>partial</title><content><TopicDescription>\
        <SubscriptionCount>3</SubscriptionCount><SizeInBytes>128</SizeInBytes>\
        <CountDetails/></TopicDescription></content></entry></feed>";
    let list = read_count_fixture("queue", FEED);
    for (index, count, size, active, dead, other) in [
        (0, None, None, None, None, None),
        (1, Some("0"), Some("0"), Some("0"), Some("0"), Some("0")),
        (2, Some("9"), Some("128"), Some("7"), None, Some("0")),
    ] {
        let runtime = &list["items"][index]["runtime"];
        assert_eq!(runtime.get("message_count"), Some(&json!(count)));
        assert_eq!(runtime.get("size_bytes"), Some(&json!(size)));
        assert_eq!(
            runtime["counts"],
            json!({
                "active": active, "dead_letter": dead, "scheduled": other,
                "transfer": other, "transfer_dead_letter": other,
            })
        );
    }
    let topics = read_count_fixture("topic", TOPICS);
    for (index, subscriptions, size, scheduled) in [
        (0, None, None, None),
        (1, Some("0"), Some("0"), Some("0")),
        (2, Some("3"), Some("128"), None),
    ] {
        let runtime = &topics["items"][index]["runtime"];
        assert_eq!(
            runtime.get("subscription_count"),
            Some(&json!(subscriptions))
        );
        assert_eq!(runtime.get("size_bytes"), Some(&json!(size)));
        assert_eq!(
            runtime.get("scheduled_message_count"),
            Some(&json!(scheduled))
        );
    }
}

fn read_count_fixture(kind: &str, feed: &'static str) -> Value {
    let entry = |name: &str| {
        let start = feed.find(&format!("<entry><title>{name}</title>")).unwrap();
        let end = feed[start..].find("</entry>").unwrap() + "</entry>".len();
        &feed[start..start + end]
    };
    let (addr, requests) = http_responses([
        Some(("200 OK", NS)),
        Some(("200 OK", feed)),
        Some(("200 OK", NS)),
        Some(("200 OK", entry("absent"))),
        Some(("200 OK", NS)),
        Some(("200 OK", entry("zero"))),
        Some(("200 OK", NS)),
        Some(("200 OK", entry("partial"))),
    ]);
    let fixture = Fixture::new(&loopback_secret(addr));
    let read = |args: &[&str]| {
        let record = value(&fixture.command(args).output().unwrap(), 0);
        assert_eq!(record["schema_version"], 1);
        assert_eq!(record["status"], "ok");
        record
    };
    let list = read(&["entity", "list", "--kind", kind]);
    assert_eq!(list["count"], 3);
    for (index, name) in ["absent", "zero", "partial"].into_iter().enumerate() {
        let fetched = read(&["entity", "get", &format!("--{kind}"), name]);
        assert_eq!(fetched["count"], 1);
        assert_eq!(fetched["items"][0][kind], name);
        assert_eq!(fetched["items"][0], list["items"][index]);
    }
    let collection = format!("$Resources/{kind}s");
    for route in [collection.as_str(), "absent", "zero", "partial"] {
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
                .starts_with(&format!("GET /{route}?"))
        );
    }
    list
}

#[test]
#[ignore = "requires the isolated credential fixture; see docs/cli.md"]
fn loopback_denial_and_deadline_use_real_processes() {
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
}

#[test]
#[ignore = "requires the isolated credential fixture; see docs/cli.md"]
fn loopback_cancellation_during_namespace_read_uses_real_process() {
    let (addr, ready) = http_fixture(None);
    let fixture = Fixture::new(&loopback_secret(addr));
    let mut command = fixture.command(&["entity", "list", "--timeout-ms", "30000"]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
        command.creation_flags(CREATE_NEW_CONSOLE);
    }
    let child = command.spawn().unwrap();
    assert!(
        ready
            .recv_timeout(WAIT)
            .expect("connection probe is in flight")
            .starts_with("GET /$namespaceinfo")
    );
    #[cfg(target_os = "linux")]
    assert!(
        Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    #[cfg(windows)]
    let child = cancel_windows(child);
    let start = Instant::now();
    assert_eq!(
        value(&child.wait_with_output().unwrap(), 130)["error"]["kind"],
        "cancelled"
    );
    assert!(start.elapsed() < Duration::from_secs(6));
}

#[cfg(windows)]
fn cancel_windows(mut child: std::process::Child) -> std::process::Child {
    eprintln!("sift-cancel: request");
    let status = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command"])
        .arg(include_str!("support/cancel-windows.ps1"))
        .env("SIFT_TEST_CANCEL_PID", child.id().to_string())
        .status();
    if !matches!(&status, Ok(exit) if exit.success()) {
        let stage = match status
            .as_ref()
            .ok()
            .and_then(std::process::ExitStatus::code)
        {
            Some(21) => "attach",
            Some(22) => "isolation",
            Some(23) => "handler",
            Some(24) => "generate",
            Some(25) => "shutdown",
            _ => "helper",
        };
        eprintln!("sift-cancel: {stage}");
        let _ = child.kill();
        let _ = child.wait();
        panic!("private console helper failed: {status:?}");
    }
    eprintln!("sift-cancel: response");
    child
}

#[test]
#[ignore = "requires the isolated credential fixture and disposable Floci"]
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
    runtime
        .block_on(mgmt.delete_queue(&queue))
        .expect("remove scratch queue");
}

#[test]
#[ignore = "requires a disposable credential store and Floci; see docs/cli.md"]
#[allow(clippy::too_many_lines)] // One ordered process workflow with real broker counts.
fn floci_guarded_writes_have_exact_preview_send_batch_and_replay_counts() {
    let secret = std::env::var("SIFT_TEST_FLOCI_CONNECTION_STRING").unwrap();
    let parsed = NamespaceConnection::parse(&secret).unwrap();
    assert!(parsed.use_development_emulator);
    assert_eq!(parsed.endpoint.host_str(), Some("127.0.0.1"));
    assert_eq!(parsed.https_base().host_str(), Some("127.0.0.1"));
    let fixture = Fixture::new_in_environment(&secret, Some(ProfileEnvironment::Prod));
    let mgmt = ManagementClient::new(&parsed).unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let source_name = format!("sift-cli-source-{}", fixture.profile.id.simple());
    let move_source = format!("sift-cli-move-{}", fixture.profile.id.simple());
    let target_name = format!("sift-cli-target-{}", fixture.profile.id.simple());
    for name in [&source_name, &move_source, &target_name] {
        rt.block_on(mgmt.create_queue(&QueueProperties {
            name: name.clone(),
            lock_duration: Duration::from_secs(60),
            ..QueueProperties::default()
        }))
        .unwrap();
    }
    let counts = |queue: &str| {
        let info = rt.block_on(mgmt.get_queue(queue)).unwrap();
        (
            info.runtime.count_details.active,
            info.runtime.count_details.dead_letter,
        )
    };
    let template = fixture.dir.path().join("single.json");
    let typed = json!({
        "format": "sift-message", "version": 3, "body": {"encoding": "base64", "data": "AP9M"},
        "ttl": {"secs": 180, "nanos": 125_000_000},
        "application_properties": [{"name": "attempt", "value": {"type": "int", "value": 3}}],
    });
    std::fs::write(&template, serde_json::to_vec_pretty(&typed).unwrap()).unwrap();
    let send = [
        "message",
        "send",
        "--queue",
        &source_name,
        "--file",
        template.to_str().unwrap(),
    ];
    assert_eq!(
        value(&fixture.command(&send).output().unwrap(), 0)["items"][0]["effect"],
        "preview"
    );
    assert_eq!(counts(&source_name), (0, 0));
    let confirm = ["--apply", "--confirm-destination", &source_name];
    let applied = fixture
        .command(&[send.as_slice(), &confirm].concat())
        .output()
        .unwrap();
    assert_eq!(value(&applied, 0)["items"][0]["effect"], "confirmed");
    assert_eq!(counts(&source_name), (1, 0));

    let batch = fixture.dir.path().join("batch.json");
    let legacy = json!({
        "format": "sift-message", "version": 1, "body": {"encoding": "utf8", "data": "legacy"},
        "ttl_seconds": 180, "application_properties": [{"name": "attempt", "value": "3"}],
    });
    std::fs::write(&batch, serde_json::to_vec(&[typed, legacy]).unwrap()).unwrap();
    let bulk = [
        "message",
        "batch",
        "--queue",
        &source_name,
        "--file",
        batch.to_str().unwrap(),
    ];
    assert_eq!(
        value(&fixture.command(&bulk).output().unwrap(), 0)["count"],
        2
    );
    assert_eq!(counts(&source_name), (1, 0));
    let applied = fixture
        .command(&[bulk.as_slice(), &confirm].concat())
        .output()
        .unwrap();
    assert_eq!(value(&applied, 0)["count"], 2);
    assert_eq!(counts(&source_name), (3, 0));

    let backend = seed_dead_letters(&fixture, &secret, &source_name, 1);
    wait_counts(|| counts(&source_name), (2, 1));
    backend.send(BrokerCommand::Shutdown);

    // A Copy leaves its lock for the broker to release. Qualify Move with
    // an independent delivery rather than relying on immediate redelivery.
    let move_seed = fixture
        .command(&[
            "message",
            "send",
            "--queue",
            &move_source,
            "--file",
            template.to_str().unwrap(),
            "--apply",
            "--confirm-destination",
            &move_source,
        ])
        .output()
        .unwrap();
    assert_eq!(value(&move_seed, 0)["count"], 1);
    let backend = seed_dead_letters(&fixture, &secret, &move_source, 1);
    wait_counts(|| counts(&move_source), (0, 1));
    backend.send(BrokerCommand::Shutdown);

    for (mode, parent, exit, source_effect, active, parent_active, dlq) in [
        ("copy", &source_name, 0, "untouched", 1, 2, 1),
        ("move", &move_source, 6, "submitted", 2, 0, 0),
    ] {
        let replay = [
            "message",
            "replay",
            "--queue",
            parent,
            "--to-queue",
            &target_name,
            "--mode",
            mode,
            "--limit",
            "1",
        ];
        assert_eq!(
            value(&fixture.command(&replay).output().unwrap(), 0)["items"][0]["effect"],
            "preview"
        );
        assert_eq!(counts(parent), (parent_active, 1));
        assert_eq!(counts(&target_name), (active - 1, 0));
        let confirm = [
            "--apply",
            "--confirm-source",
            parent,
            "--confirm-destination",
            &target_name,
        ];
        let applied = fixture
            .command(&[replay.as_slice(), &confirm].concat())
            .output()
            .unwrap();
        let receipt = value(&applied, exit);
        assert_eq!(receipt["items"][0]["effect"], "confirmed");
        assert_eq!(receipt["items"][0]["source_effect"], source_effect);
        assert_eq!(counts(&target_name), (active, 0));
        wait_counts(|| counts(parent), (parent_active, dlq));
    }
    let peek = fixture
        .command(&[
            "message",
            "peek",
            "--queue",
            &target_name,
            "--limit",
            "2",
            "--include-payload",
        ])
        .output()
        .unwrap();
    let rows = value(&peek, 0);
    assert_eq!(rows["count"], 2);
    assert!(
        rows["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["payload"]["data"] == "AP9M")
    );
    let mut child = fixture
        .command(&[
            "message",
            "send",
            "--queue",
            &target_name,
            "--file",
            template.to_str().unwrap(),
            "--apply",
            "--confirm-destination",
            &target_name,
        ])
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    let lost_receipt = child.wait_with_output().unwrap();
    assert_eq!(lost_receipt.status.code(), Some(6));
    assert!(String::from_utf8_lossy(&lost_receipt.stderr).contains("Reconcile before retrying"));
    assert_eq!(counts(&target_name), (3, 0));
    assert_eq!(counts(&source_name), (2, 1));
    for queue in [&source_name, &move_source, &target_name] {
        rt.block_on(mgmt.delete_queue(queue)).unwrap();
    }
}

#[test]
#[ignore = "requires a disposable credential store; see docs/cli.md"]
fn loopback_apply_rejects_a_replaced_credential_before_connecting() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let mut fixture = Fixture::new_in_environment(
        &format!(
            "Endpoint=sb://{address};SharedAccessKeyName=dev;SharedAccessKey={SECRET};\
             UseDevelopmentEmulator=true;ManagementEndpoint=http://{address}/"
        ),
        Some(ProfileEnvironment::Staging),
    );
    fixture.profile.endpoint = Some("sb://127.0.0.1:2/".parse().unwrap());
    let mut config = AppConfig::default();
    config.profiles.push(fixture.profile.clone());
    config
        .save_to(&fixture.dir.path().join("config.toml"))
        .unwrap();
    let path = fixture.dir.path().join("single.json");
    std::fs::write(
        &path,
        br#"{"format":"sift-message","version":1,"body":{"encoding":"utf8","data":"fixture"}}"#,
    )
    .unwrap();
    let output = fixture
        .command(&[
            "message",
            "send",
            "--queue",
            "orders",
            "--file",
            path.to_str().unwrap(),
            "--apply",
        ])
        .output()
        .unwrap();
    let receipt = value(&output, 3);
    assert_eq!(receipt["items"][0]["effect"], "not_sent");
    assert!(
        receipt["error"]["message"]
            .as_str()
            .unwrap()
            .contains("not bound")
    );
    listener.set_nonblocking(true).unwrap();
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

fn wait_counts(read: impl Fn() -> (i64, i64), expected: (i64, i64)) {
    let until = Instant::now() + Duration::from_secs(8);
    loop {
        let actual = read();
        if actual == expected {
            return;
        }
        assert!(
            Instant::now() < until,
            "expected {expected:?}, got {actual:?}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn seed_dead_letters(
    fixture: &Fixture,
    secret: &str,
    queue: &str,
    count: u32,
) -> sift_backend::BackendHandle {
    let (backend, events) = sift_backend::spawn(Arc::new(|| {}));
    let ns = fixture.profile.id;
    let req = backend.next_request();
    backend.send(BrokerCommand::Connect {
        req,
        profile: fixture.profile.clone(),
        secret: SecretString::from(secret),
    });
    assert!(matches!(events.recv_timeout(WAIT).unwrap(),
        Event::Connected { req: actual, ns: actual_ns, result: Ok(_) } if actual == req && actual_ns == ns));
    let source = MessageSource::main(EntityPath::Queue(queue.into()));
    let mut remaining = count;
    while remaining > 0 {
        let req = backend.next_request();
        backend.send(BrokerCommand::ReceiveMessages {
            req,
            ns,
            source: source.clone(),
            mode: ReceiveMode::PeekLock,
            count: remaining,
        });
        let Event::Messages {
            req: actual,
            result: Ok(rows),
            ..
        } = events.recv_timeout(WAIT).unwrap()
        else {
            panic!("expected locked seed deliveries");
        };
        assert_eq!(actual, req);
        assert!(!rows.is_empty());
        remaining -= u32::try_from(rows.len()).unwrap();
        for row in rows {
            let req = backend.next_request();
            backend.send(BrokerCommand::ActOnLocks {
                req,
                ns,
                source: source.clone(),
                selected: vec![HeldDelivery {
                    sequence_number: row.sequence_number,
                    lock_token: row.lock_token.unwrap(),
                }],
                action: LockAction::Settle(Disposition::DeadLetter {
                    reason: Some("fixture".into()),
                    description: Some("seed for guarded replay".into()),
                }),
            });
            let Event::LocksFinished {
                req: actual,
                report,
                ..
            } = events.recv_timeout(WAIT).unwrap()
            else {
                panic!("expected the seed disposition receipt");
            };
            assert_eq!(req, actual);
            assert_eq!(report.entries.len(), 1);
            assert_eq!(report.entries[0].outcome, LockOutcome::Submitted);
        }
    }
    backend
}

#[test]
#[ignore = "requires a disposable credential store and Floci; see docs/cli.md"]
fn floci_cross_profile_move_stops_at_the_unconfirmed_publish() {
    check_cross_profile_move(publish_peer::Fault::LostAck, "120000");
}

#[test]
#[ignore = "requires a disposable credential store and Floci; see docs/cli.md"]
fn floci_cross_profile_move_deadline_keeps_precise_receipts() {
    check_cross_profile_move(publish_peer::Fault::HoldAck, "5000");
}

fn check_cross_profile_move(fault: publish_peer::Fault, deadline_ms: &str) {
    let secret = std::env::var("SIFT_TEST_FLOCI_CONNECTION_STRING").unwrap();
    let parsed = NamespaceConnection::parse(&secret).unwrap();
    assert!(parsed.use_development_emulator);
    assert_eq!(parsed.endpoint.host_str(), Some("127.0.0.1"));
    assert_eq!(parsed.https_base().host_str(), Some("127.0.0.1"));
    let mut fixture = Fixture::new(&secret);
    let queue = format!("sift-cli-replay-{}", fixture.profile.id.simple());
    let mgmt = ManagementClient::new(&parsed).unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(mgmt.create_queue(&QueueProperties {
        name: queue.clone(),
        lock_duration: Duration::from_secs(180),
        ..QueueProperties::default()
    }))
    .unwrap();
    let counts = || {
        let info = rt.block_on(mgmt.get_queue(&queue)).unwrap();
        (
            info.runtime.count_details.active,
            info.runtime.count_details.dead_letter,
        )
    };
    let path = fixture.dir.path().join("seeds.json");
    let row = json!({"format":"sift-message","version":1,"body":{"encoding":"utf8","data":"seed"}});
    std::fs::write(
        &path,
        serde_json::to_vec(&[row.clone(), row.clone(), row]).unwrap(),
    )
    .unwrap();
    let seeds = fixture
        .command(&[
            "message",
            "batch",
            "--queue",
            &queue,
            "--file",
            path.to_str().unwrap(),
            "--apply",
        ])
        .output()
        .unwrap();
    assert_eq!(value(&seeds, 0)["count"], 3);
    let backend = seed_dead_letters(&fixture, &secret, &queue, 3);
    wait_counts(counts, (0, 3));
    backend.send(BrokerCommand::Shutdown);

    let destination = "Replay destination";
    let (requests, peer) = start_replay_destination(&mut fixture, destination, fault);
    let args = [
        "message",
        "replay",
        "--queue",
        &queue,
        "--to-queue",
        "orders",
        "--destination-profile",
        destination,
        "--mode",
        "move",
        "--limit",
        "3",
    ];
    let preview = fixture.command(&args).output().unwrap();
    assert_eq!(value(&preview, 0)["items"][0]["effect"], "preview");
    assert!(requests.try_recv().is_err());
    assert_eq!(counts(), (0, 3));
    let started = Instant::now();
    let applied = fixture
        .command(&[args.as_slice(), &["--apply", "--timeout-ms", deadline_ms]].concat())
        .output()
        .unwrap();
    if matches!(fault, publish_peer::Fault::LostAck) {
        assert!(
            started.elapsed() < Duration::from_secs(115),
            "the worker must stop before the CLI deadline"
        );
    }
    let receipt = value(&applied, 6);
    let rows = receipt["items"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["effect"], "confirmed");
    assert_eq!(rows[0]["source_effect"], "submitted");
    assert_eq!(rows[1]["effect"], "unknown");
    assert_eq!(rows[1]["source_effect"], "untouched");
    assert_eq!(rows[2]["effect"], "not_sent");
    assert_eq!(rows[2]["source_effect"], "untouched");
    assert_eq!(peer.join().unwrap(), 2);
    wait_counts(counts, (0, 2));
    rt.block_on(mgmt.delete_queue(&queue)).unwrap();
}

fn start_replay_destination(
    fixture: &mut Fixture,
    name: &str,
    fault: publish_peer::Fault,
) -> (mpsc::Receiver<String>, std::thread::JoinHandle<usize>) {
    let (http, requests) = http_responses([
        Some(("200 OK", NS)),
        Some(("200 OK", publish_peer::QUEUE)),
        Some(("200 OK", publish_peer::QUEUE)),
    ]);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let listener = rt
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let address = listener.local_addr().unwrap();
    fixture.add_peer(
        name,
        &format!(
            "Endpoint=sb://{address};SharedAccessKeyName=dev;SharedAccessKey={SECRET};\
             UseDevelopmentEmulator=true;ManagementEndpoint=http://{http}/"
        ),
    );
    let peer = std::thread::spawn(move || {
        rt.block_on(async {
            tokio::time::timeout(WAIT, publish_peer::peer(listener, fault))
                .await
                .unwrap()
        })
    });
    (requests, peer)
}

fn cli() -> Command {
    executable::command()
}

fn private_vault_cli(dir: &Path) -> Command {
    assert_eq!(
        std::env::var("SIFT_CLI_TEST_PRIVATE_VAULT").as_deref(),
        Ok("1")
    );
    let mut command = cli();
    command.env("SIFT_CONFIG_DIR", dir).stdin(Stdio::null());
    command
}

fn add_sas_profile(command: &mut Command, name: &str, secret: &str) -> Output {
    command.args([
        "profile",
        "add",
        "--name",
        name,
        "--auth",
        "sas",
        "--secret-stdin",
        "--apply",
    ]);
    with_secret(command, secret)
}

fn with_secret(command: &mut Command, secret: &str) -> Output {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(secret.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

#[test]
#[ignore = "requires a disposable OS credential store and a local rejecting HTTPS proxy"]
#[allow(clippy::too_many_lines)] // One saved profile through refusal, rotation and removal.
fn loopback_principal_profile_uses_its_saved_cloud_and_versioned_secret() {
    use sift_core::config::AuthMethod;
    use sift_core::connection::AzureCloud;

    const TENANT: &str = "11111111-1111-4111-8111-111111111111";
    const CLIENT: &str = "22222222-2222-4222-8222-222222222222";
    const ROTATED: &str = "rotated-client-secret-canary";
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.toml");
    let load = || AppConfig::load_from(&config_path).unwrap();
    let command = || private_vault_cli(dir.path());
    let added = with_secret(
        command().args([
            "profile",
            "add",
            "--name",
            PROFILE,
            "--auth",
            "service-principal",
            "--namespace",
            "fixture.servicebus.chinacloudapi.cn",
            "--cloud",
            "china",
            "--tenant",
            TENANT,
            "--client-id",
            CLIENT,
            "--queue",
            "Orders",
            "--secret-stdin",
            "--apply",
        ]),
        SECRET,
    );
    let response = value(&added, 0);
    assert_eq!(response["items"][0]["profile"]["auth"], "service_principal");
    assert_eq!(response["items"][0]["profile"]["cloud"], "china");
    let mut config = load();
    let saved = config.profiles[0].clone();
    let old_key = saved.secret_ref().unwrap();
    assert_eq!(
        saved.auth,
        AuthMethod::ServicePrincipal {
            tenant_id: TENANT.parse().unwrap(),
            client_id: CLIENT.parse().unwrap()
        }
    );
    assert!(
        KeyringStore
            .get(&old_key)
            .unwrap()
            .is_some_and(|secret| secret.expose() == SECRET)
    );

    let mut poison = command();
    poison.env("DBUS_SESSION_BUS_ADDRESS", "poison:").args([
        "entity",
        "delete",
        "--profile",
        PROFILE,
        "--queue",
        "POISON",
        "--apply",
    ]);
    let refused = value(&poison.output().unwrap(), 3);
    assert_eq!(
        refused["error"]["message"],
        "Entity-scoped profiles cannot perform namespace management."
    );
    config.profiles[0].cloud = Some(AzureCloud::Public);
    config.save_to(&config_path).unwrap();
    let check = [
        "profile",
        "check",
        "--profile",
        PROFILE,
        "--timeout-ms",
        "8000",
    ];
    let wrong_cloud = command()
        .env("DBUS_SESSION_BUS_ADDRESS", "poison:")
        .args(check)
        .output()
        .unwrap();
    assert_eq!(value(&wrong_cloud, 2)["error"]["kind"], "invalid_input");
    config.profiles[0] = saved;
    config.save_to(&config_path).unwrap();

    let (proxy, contact) = http_fixture(Some(("403 Forbidden", SECRET)));
    let proxy = format!("http://{proxy}");
    let mut use_principal = command();
    use_principal.args(check);
    for name in [
        "HTTP_PROXY",
        "http_proxy",
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
    ] {
        use_principal.env(name, &proxy);
    }
    let refused = use_principal
        .env_remove("NO_PROXY")
        .env_remove("no_proxy")
        .output()
        .unwrap();
    assert_eq!(value(&refused, 3)["error"]["kind"], "authorization");
    assert_eq!(
        contact.recv_timeout(WAIT).unwrap().trim_end(),
        "CONNECT login.partner.microsoftonline.cn:443 HTTP/1.1"
    );

    let rotated = with_secret(
        command().args([
            "profile",
            "update",
            "--profile",
            PROFILE,
            "--secret-stdin",
            "--apply",
        ]),
        ROTATED,
    );
    value(&rotated, 0);
    for stream in [&rotated.stdout, &rotated.stderr] {
        assert!(!String::from_utf8_lossy(stream).contains(ROTATED));
    }
    let new_key = load().profiles[0].secret_ref().unwrap();
    assert_ne!(old_key, new_key);
    assert!(KeyringStore.get(&old_key).unwrap().is_none());
    assert!(
        KeyringStore
            .get(&new_key)
            .unwrap()
            .is_some_and(|secret| secret.expose() == ROTATED)
    );
    let persisted = std::fs::read_to_string(&config_path).unwrap();
    assert!(!persisted.contains(SECRET) && !persisted.contains(ROTATED));
    value(
        &command()
            .args(["profile", "remove", "--profile", PROFILE, "--apply"])
            .output()
            .unwrap(),
        0,
    );
    assert!(KeyringStore.get(&new_key).unwrap().is_none());
    assert_eq!(load().profiles.len(), 0);
}

#[test]
#[ignore = "requires a disposable OS credential store; see docs/cli.md"]
fn loopback_scoped_binding_rotates_and_retires_with_the_profile() {
    use sift_core::secrets::verify_scoped_sas_credential;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let command = || private_vault_cli(dir.path());
    let input = format!(
        "{};EntityPath=Orders",
        loopback_secret("127.0.0.1:1".parse().unwrap())
    );
    let first = add_sas_profile(&mut command(), PROFILE, &input);
    value(&first, 0);
    let load = || AppConfig::load_from(&path).unwrap().profiles.remove(0);
    let approved = load();
    let key = approved.secret_ref().unwrap();
    let proof = approved.sas_credential_binding_ref().unwrap();
    let read = || {
        let secret = KeyringStore.get(&key).unwrap().unwrap();
        NamespaceConnection::parse(secret.expose()).unwrap()
    };
    let verify = |profile: &NamespaceProfile| {
        verify_scoped_sas_credential(profile, &read(), &KeyringStore).unwrap()
    };
    assert!(
        matches!(verify(&approved), Some(sift_core::connection::DataScope::Queue { name }) if name == "Orders")
    );
    let rotated = input.replace(SECRET, "other-fixture-key");
    let original = std::fs::read(&path).unwrap();
    for changed in [
        rotated.replace("sb://127.0.0.1:1", "sb://127.0.0.1:2"),
        rotated.replace("http://127.0.0.1:1", "http://127.0.0.1:2"),
        rotated.replace("KeyName=dev", "KeyName=other"),
        rotated.replace("Orders", "Other"),
        rotated.replace(";EntityPath=Orders", ""),
    ] {
        let refused = with_secret(
            command().args([
                "profile",
                "update",
                "--profile",
                PROFILE,
                "--secret-stdin",
                "--apply",
            ]),
            &changed,
        );
        assert_eq!(value(&refused, 4)["error"]["kind"], "conflict");
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert!(verify(&approved).is_some());
    }
    KeyringStore
        .set(&key, &SecretString::from(rotated.as_str()))
        .unwrap();
    assert!(verify(&approved).is_none());
    let output = with_secret(
        command().args([
            "profile",
            "update",
            "--profile",
            PROFILE,
            "--secret-stdin",
            "--apply",
        ]),
        &rotated,
    );
    value(&output, 0);
    let next = load();
    assert_eq!(next.secret_ref(), Some(key));
    assert!(KeyringStore.get(&proof).unwrap().is_none());
    assert!(verify(&approved).is_none());
    assert!(verify(&next).is_some());
    let binding = next.sas_credential_binding_ref().unwrap();
    let marker = KeyringStore.get(&binding).unwrap().unwrap();
    let config = std::fs::read_to_string(path).unwrap();
    for text in [
        config.as_str(),
        std::str::from_utf8(&output.stdout).unwrap(),
        std::str::from_utf8(&output.stderr).unwrap(),
    ] {
        assert!(!text.contains("other-fixture-key") && !text.contains(marker.expose()));
    }
    let remove = command()
        .args(["profile", "remove", "--profile", PROFILE, "--apply"])
        .output()
        .unwrap();
    value(&remove, 0);
    assert!(KeyringStore.get(&binding).unwrap().is_none());
    assert!(KeyringStore.get(&key).unwrap().is_none());
}

#[test]
#[ignore = "requires a disposable OS credential store; see docs/cli.md"]
fn loopback_legacy_refresh_requires_production_confirmation_before_any_save() {
    let secret = loopback_secret("127.0.0.1:1".parse().unwrap());
    let fixture = Fixture::new_in_environment(&secret, Some(ProfileEnvironment::Prod));
    let file = fixture.dir.path().join("legacy.config");
    let rotated = secret.replace(SECRET, "updated-key");
    std::fs::write(&file, format!(r#"<serviceBusNamespaces><add key="{PROFILE}" value="{rotated}"/></serviceBusNamespaces>"#)).unwrap();
    let import = |extra: &[&str]| {
        private_vault_cli(fixture.dir.path())
            .args([
                "profile",
                "import-legacy",
                "--file",
                file.to_str().unwrap(),
                "--apply",
            ])
            .args(extra)
            .output()
            .unwrap()
    };
    let config = fixture.dir.path().join("config.toml");
    let before = std::fs::read(&config).unwrap();
    let matches_key = |expected: &str| {
        KeyringStore
            .get(&fixture.keys[0])
            .unwrap()
            .unwrap()
            .expose()
            == expected
    };
    for args in [&[][..], &["--confirm", "wrong"]] {
        assert_eq!(value(&import(args), 2)["error"]["kind"], "invalid_input");
        assert_eq!(std::fs::read(&config).unwrap(), before);
        assert!(matches_key(&secret));
    }
    assert_eq!(
        value(&import(&["--confirm", PROFILE]), 0)["items"][0]["updated"],
        1
    );
    assert!(matches_key(&rotated));
    assert!(
        AppConfig::load_from(&config)
            .unwrap()
            .check_profile_connection(fixture.profile.id, Some(&fixture.profile))
            .is_err()
    );
}

#[test]
#[ignore = "requires a disposable OS credential store; see docs/cli.md"]
fn loopback_headless_vault_creates_reads_and_deletes_desktop_compatible_credentials() {
    let (address, request) = http_fixture(Some(("200 OK", NAMESPACE_ATOM)));
    let secret = loopback_secret(address);
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    let output = add_sas_profile(&mut private_vault_cli(dir.path()), PROFILE, &secret);
    assert_eq!(value(&output, 0)["items"][0]["applied"], true);
    let saved = AppConfig::load_from(&config).unwrap();
    assert_eq!(saved.profiles.len(), 1);
    let profile = &saved.profiles[0];
    let key = SecretRef::new(profile.id, SecretKind::ConnectionString);
    assert_eq!(KeyringStore.get(&key).unwrap().unwrap().expose(), secret);
    assert!(!std::fs::read_to_string(&config).unwrap().contains(SECRET));

    let selector = profile.id.to_string();
    let check = private_vault_cli(dir.path())
        .args(["profile", "check", "--profile", &selector])
        .env("NO_PROXY", "127.0.0.1,localhost")
        .output()
        .unwrap();
    assert_eq!(value(&check, 0)["items"][0]["connection"], "verified");
    assert!(
        request
            .recv_timeout(WAIT)
            .unwrap()
            .starts_with("GET /$namespaceinfo")
    );
    let remove = private_vault_cli(dir.path())
        .args(["profile", "remove", "--profile", &selector, "--apply"])
        .output()
        .unwrap();
    assert_eq!(value(&remove, 0)["items"][0]["applied"], true);
    assert_eq!(AppConfig::load_from(&config).unwrap().profiles.len(), 0);
    assert!(KeyringStore.get(&key).unwrap().is_none());
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires an isolated, unlocked Secret Service session; see docs/cli.md"]
fn loopback_headless_vault_leaves_config_and_item_when_service_is_unavailable() {
    let secret = loopback_secret("127.0.0.1:1".parse().unwrap());
    let fixture = Fixture::new(&secret);
    let config = fixture.dir.path().join("config.toml");
    let before = std::fs::read(&config).unwrap();
    let absent_bus = format!(
        "unix:path={}",
        fixture.dir.path().join("absent.sock").display()
    );
    let mut add = private_vault_cli(fixture.dir.path());
    add.env("DBUS_SESSION_BUS_ADDRESS", &absent_bus);
    assert_eq!(
        value(&add_sas_profile(&mut add, "New SAS", &secret), 3)["error"]["kind"],
        "authorization"
    );
    let remove = fixture
        .command(&["profile", "remove", "--apply"])
        .env("DBUS_SESSION_BUS_ADDRESS", &absent_bus)
        .output()
        .unwrap();
    assert_eq!(value(&remove, 3)["error"]["kind"], "authorization");
    assert_eq!(std::fs::read(config).unwrap(), before);
    assert_eq!(
        KeyringStore
            .get(&fixture.keys[0])
            .unwrap()
            .unwrap()
            .expose(),
        secret
    );
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "locks the disposable test keyring; run alone and last in a private session"]
fn headless_vault_leaves_config_and_item_when_collection_is_locked() {
    use secret_service::{EncryptionType, blocking::SecretService};
    use std::collections::HashMap;

    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    let secret = loopback_secret("127.0.0.1:1".parse().unwrap());
    let output = add_sas_profile(&mut private_vault_cli(dir.path()), PROFILE, &secret);
    value(&output, 0);
    let before = std::fs::read(&config).unwrap();
    let saved = AppConfig::load_from(&config).unwrap();
    let key = SecretRef::new(saved.profiles[0].id, SecretKind::ConnectionString);
    let account = key.account();
    let store = SecretService::connect(EncryptionType::Dh).unwrap();
    let collection = store.get_default_collection().unwrap();
    let search = || {
        store
            .search_items(HashMap::from([
                ("service", "sift"),
                ("username", account.as_str()),
            ]))
            .unwrap()
    };
    let found = search();
    assert_eq!(found.unlocked.len(), 1);
    let existing = &found.unlocked[0].item_path;
    collection.lock().unwrap();
    assert!(collection.is_locked().unwrap());

    let add = add_sas_profile(&mut private_vault_cli(dir.path()), "New SAS", &secret);
    assert_eq!(value(&add, 3)["error"]["kind"], "authorization");
    let remove = private_vault_cli(dir.path())
        .args(["profile", "remove", "--profile", PROFILE, "--apply"])
        .output()
        .unwrap();
    assert_eq!(value(&remove, 3)["error"]["kind"], "authorization");
    assert_eq!(std::fs::read(config).unwrap(), before);
    assert!(collection.is_locked().unwrap());
    let found = search();
    assert!(found.unlocked.is_empty());
    assert_eq!(found.locked.len(), 1);
    assert_eq!(&found.locked[0].item_path, existing);
}

#[test]
#[ignore = "requires an isolated, unlocked Secret Service session; see docs/cli.md"]
fn loopback_profile_snapshot_never_pairs_old_approval_with_a_rotated_secret() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let fixture = Fixture::new(&loopback_secret("127.0.0.1:1".parse().unwrap()));
    let rotated = SecretString::from(loopback_secret(listener.local_addr().unwrap()));
    let config_path = fixture.dir.path().join("config.toml");
    let delete = || fixture.command(&["entity", "delete", "--queue", "orders", "--apply"]);
    AppConfig::update_at(&config_path, |config| -> Result<(), ConfigError> {
        KeyringStore.set(&fixture.keys[0], &rotated).unwrap();
        // The new credential is visible but its Production guard is not yet on disk.
        let output = delete().output().unwrap();
        assert_eq!(value(&output, 4)["error"]["kind"], "conflict");
        let saved = config.profile_mut(fixture.profile.id).unwrap();
        saved.environment = Some(ProfileEnvironment::Prod);
        saved.management_endpoint = Some(
            NamespaceConnection::parse(rotated.expose())
                .unwrap()
                .https_base(),
        );
        saved.mark_credential_changed();
        Ok(())
    })
    .unwrap();
    let output = delete().output().unwrap();
    assert_eq!(value(&output, 2)["error"]["kind"], "invalid_input");
    listener.set_nonblocking(true).unwrap();
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
#[ignore = "requires an isolated, unlocked Secret Service session; see docs/cli.md"]
fn loopback_profile_rejects_a_different_emulator_management_destination() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let fixture = Fixture::new(&loopback_secret(listener.local_addr().unwrap()));
    let path = fixture.dir.path().join("config.toml");
    AppConfig::update_at(&path, |config| -> Result<(), ConfigError> {
        config
            .profile_mut(fixture.profile.id)
            .unwrap()
            .management_endpoint = Some("http://127.0.0.1:1/other/".parse().unwrap());
        Ok(())
    })
    .unwrap();
    let output = fixture
        .command(&["entity", "delete", "--queue", "orders", "--apply"])
        .output()
        .unwrap();
    assert_eq!(value(&output, 4)["error"]["kind"], "conflict");
    listener.set_nonblocking(true).unwrap();
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
#[ignore = "requires an isolated, unlocked Secret Service session; see docs/cli.md"]
fn loopback_profile_rejects_a_different_persisted_credential_destination() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let fixture = Fixture::new(&loopback_secret(listener.local_addr().unwrap()));
    let config_path = fixture.dir.path().join("config.toml");
    AppConfig::update_at(&config_path, |config| -> Result<(), ConfigError> {
        let profile = config.profile_mut(fixture.profile.id).unwrap();
        profile.endpoint = Some("sb://127.0.0.1:5/".parse().unwrap());
        profile.environment = Some(ProfileEnvironment::Dev);
        Ok(())
    })
    .unwrap();
    let output = fixture
        .command(&["entity", "delete", "--queue", "orders", "--apply"])
        .output()
        .unwrap();
    assert_eq!(value(&output, 4)["error"]["kind"], "conflict");
    listener.set_nonblocking(true).unwrap();
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

const NAMESPACE_ATOM: &str = "<entry><content><NamespaceInfo><Name>fixture</Name>\
    </NamespaceInfo></content></entry>";
const TOPIC_ATOM: &str =
    "<entry><title>orders</title><content><TopicDescription/></content></entry>";
const QUEUE_ATOM: &str = "<entry><title>orders</title><content><QueueDescription>\
    <UserMetadata>original</UserMetadata></QueueDescription></content></entry>";
const RULE_ATOM: &str = "<feed xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\" \
    xmlns:sb=\"http://schemas.microsoft.com/netservices/2010/10/servicebus/connect\"><entry>\
    <title>selector</title><content><RuleDescription><Filter xsi:type=\"sb:SqlFilter\">\
    <SqlExpression>priority = 1</SqlExpression></Filter></RuleDescription></content></entry></feed>";

struct ManagementReply {
    request: &'static str,
    etag: Option<&'static str>,
    body: &'static str,
}

struct ManagementRequest {
    line: String,
    headers: std::collections::HashMap<String, String>,
    body: String,
}

fn read_management_request(stream: &std::net::TcpStream) -> ManagementRequest {
    stream.set_read_timeout(Some(WAIT)).unwrap();
    let mut input = BufReader::new(stream);
    let mut line = String::new();
    assert_ne!(input.read_line(&mut line).unwrap(), 0);
    let mut headers = std::collections::HashMap::new();
    loop {
        let mut header = String::new();
        assert_ne!(input.read_line(&mut header).unwrap(), 0);
        if header == "\r\n" {
            break;
        }
        let (name, value) = header.trim_end().split_once(':').unwrap();
        headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
    }
    let size = headers
        .get("content-length")
        .map_or(0, |len| len.parse().unwrap());
    assert!(size <= 64 * 1024, "unexpectedly large topology request");
    let mut body = vec![0; size];
    input.read_exact(&mut body).unwrap();
    ManagementRequest {
        line,
        headers,
        body: String::from_utf8(body).unwrap(),
    }
}

fn write_management_reply(
    stream: &mut std::net::TcpStream,
    status: &str,
    etag: Option<&str>,
    body: &str,
) {
    let etag = etag.map_or_else(String::new, |value| format!("ETag: {value}\r\n"));
    write!(
        stream,
        "HTTP/1.1 {status}\r\n{etag}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
}

fn serve_management(
    listener: TcpListener,
    responses: Vec<ManagementReply>,
) -> mpsc::Receiver<TcpListener> {
    let (done, finished) = mpsc::channel();
    std::thread::spawn(move || {
        for response in responses {
            let (mut stream, _) = listener.accept().unwrap();
            let request = read_management_request(&stream);
            assert!(
                request.line.starts_with(response.request),
                "{}",
                request.line
            );
            let headers = request.headers;
            if response.request.starts_with("PUT /unconfirmed?") {
                assert_ne!(request.body, "");
                // Receive the write but leave its outcome unknown until the
                // CLI times out and drops the HTTP connection.
                match stream.read(&mut [0]) {
                    Ok(0) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {}
                    other => panic!("expected client disconnect, got {other:?}"),
                }
                continue;
            }
            let status = if response.request.starts_with("PUT /first?")
                || response.request.starts_with("PUT /third?")
            {
                assert!(!headers.contains_key("if-match"));
                assert!(request.body.contains("QueueDescription"));
                "201 Created"
            } else if response.request.starts_with("PUT /second?")
                || (response.request.starts_with("GET /denied?") && !response.body.is_empty())
            {
                assert!(!headers.contains_key("if-match"));
                "403 Forbidden"
            } else if response.request.starts_with("PUT ") {
                assert_eq!(headers.get("if-match").unwrap(), "\"observed\"");
                assert!(request.body.contains("requested"));
                "412 Precondition Failed"
            } else if response.body.is_empty() {
                "404 Not Found"
            } else {
                "200 OK"
            };
            write_management_reply(&mut stream, status, response.etag, response.body);
        }
        done.send(listener).unwrap();
    });
    finished
}

fn management_script(responses: Vec<ManagementReply>) -> (Fixture, mpsc::Receiver<TcpListener>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let fixture = Fixture::new(&loopback_secret(listener.local_addr().unwrap()));
    let probe = ManagementReply {
        request: "GET /$namespaceinfo",
        etag: None,
        body: NAMESPACE_ATOM,
    };
    let mut script = vec![probe];
    script.extend(responses);
    (fixture, serve_management(listener, script))
}

fn assert_no_further_write(listener: &mpsc::Receiver<TcpListener>) {
    let listener = listener.recv_timeout(WAIT).unwrap();
    listener.set_nonblocking(true).unwrap();
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
#[ignore = "requires an isolated, unlocked Secret Service session; see docs/cli.md"]
fn loopback_delete_checks_the_entity_kind_and_refuses_weak_revisions() {
    for (body, etag, kind) in [
        (TOPIC_ATOM, "\"topic\"", "not_found"),
        (QUEUE_ATOM, "W/\"queue\"", "unsupported"),
    ] {
        let (fixture, listener) = management_script(vec![ManagementReply {
            request: "GET /orders?",
            etag: Some(etag),
            body,
        }]);
        let output = fixture
            .command(&["entity", "delete", "--queue", "orders", "--apply"])
            .output()
            .unwrap();
        assert_eq!(value(&output, 4)["error"]["kind"], kind);
        assert_no_further_write(&listener);
    }
}

#[test]
#[ignore = "requires an isolated, unlocked Secret Service session; see docs/cli.md"]
fn loopback_stale_update_does_not_reapply_over_a_concurrent_edit() {
    let (fixture, listener) = management_script(vec![
        ManagementReply {
            request: "GET /orders?",
            etag: Some("\"observed\""),
            body: QUEUE_ATOM,
        },
        ManagementReply {
            request: "PUT /orders?",
            etag: None,
            body: "",
        },
    ]);
    let edit = fixture.dir.path().join("edit.json");
    std::fs::write(&edit, r#"{"user_metadata":"requested"}"#).unwrap();
    let output = fixture
        .command(&[
            "entity",
            "update",
            "--queue",
            "orders",
            "--apply",
            "--file",
            edit.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(value(&output, 4)["error"]["kind"], "conflict");
    assert_no_further_write(&listener);
}

#[test]
#[ignore = "requires an isolated, unlocked Secret Service session; see docs/cli.md"]
fn loopback_import_refuses_rule_replacement_before_other_writes() {
    let (fixture, listener) = management_script(vec![
        ManagementReply {
            request: "GET /new-queue?",
            etag: None,
            body: "",
        },
        ManagementReply {
            request: "GET /events/subscriptions/worker/rules?",
            etag: None,
            body: RULE_ATOM,
        },
    ]);
    let import = fixture.dir.path().join("import.json");
    let data = sift_mgmt::NamespaceExport {
        queues: vec![QueueProperties {
            name: "new-queue".into(),
            ..QueueProperties::default()
        }],
        rules: vec![sift_mgmt::RuleProperties {
            topic: "events".into(),
            subscription: "worker".into(),
            name: "selector".into(),
            filter: sift_mgmt::RuleFilter::Sql {
                expression: "priority = 2".into(),
            },
            action: None,
        }],
        ..sift_mgmt::NamespaceExport::default()
    };
    std::fs::write(&import, serde_json::to_vec(&data).unwrap()).unwrap();
    let output = fixture
        .command(&[
            "namespace",
            "import",
            "--overwrite",
            "--apply",
            "--file",
            import.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(value(&output, 4)["error"]["kind"], "unsupported");
    assert_no_further_write(&listener);
}

#[test]
#[ignore = "requires a disposable native credential store; see docs/cli.md"]
fn loopback_import_review_prints_a_read_only_per_entity_plan() {
    let (fixture, listener) = management_script(vec![
        import_reply("GET /orders?", QUEUE_ATOM),
        import_reply("GET /$namespaceinfo", NAMESPACE_ATOM),
        import_reply("GET /orders?", QUEUE_ATOM),
    ]);
    let input = fixture.dir.path().join("review.json");
    let data = sift_mgmt::NamespaceExport {
        queues: vec![QueueProperties {
            name: "orders".into(),
            ..QueueProperties::default()
        }],
        ..sift_mgmt::NamespaceExport::default()
    };
    std::fs::write(&input, serde_json::to_vec(&data).unwrap()).unwrap();
    let output = fixture
        .command(&[
            "namespace",
            "import",
            "--review",
            "--file",
            input.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    let envelope = value(&output, 0);
    let record = &envelope["items"][0];
    assert_eq!(record["applied"], false);
    assert_eq!(record["rows"][0]["desired"]["properties"]["name"], "orders");
    assert_eq!(record["rows"][0]["decision"]["state"], "skip");
    assert_eq!(record["overwrite"], false);
    assert_eq!(record["profile_id"], fixture.profile.id.to_string());
    // Changing only the policy requires a fresh observation. The existing
    // queue cannot be overwritten without a strong revision.
    let file = input.to_str().unwrap();
    let apply = |options: &[&str]| {
        fixture
            .command(&["namespace", "import", "--file", file, "--apply"])
            .args(options)
            .output()
            .unwrap()
    };
    let refused = value(&apply(&["--overwrite"]), 4);
    assert_eq!(
        refused["error"]["import_rows"][0]["result"],
        "not_attempted"
    );
    let stale = listener.recv_timeout(WAIT).unwrap();

    // The same file and profile names now identify different content and a
    // different Production destination. A past review grants no permission.
    std::fs::write(&input, r#"{"sift_export_version":1,"queues":[{"name":"first"},{"name":"orders"},{"name":"third"}]}"#).unwrap();
    let new = TcpListener::bind("127.0.0.1:0").unwrap();
    let secret = loopback_secret(new.local_addr().unwrap());
    AppConfig::update_at(
        &fixture.dir.path().join("config.toml"),
        |config| -> Result<(), ConfigError> {
            let saved = config.profile_mut(fixture.profile.id).unwrap();
            saved.environment = Some(ProfileEnvironment::Prod);
            saved.mark_credential_changed();
            saved.management_endpoint =
                Some(NamespaceConnection::parse(&secret).unwrap().https_base());
            KeyringStore.set(&fixture.keys[0], &SecretString::from(secret))?;
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(value(&apply(&[]), 2)["error"]["kind"], "invalid_input");
    let listener = serve_management(
        new,
        vec![
            import_reply("GET /$namespaceinfo", NAMESPACE_ATOM),
            import_reply("GET /first?", ""),
            import_reply("GET /orders?", QUEUE_ATOM),
            import_reply("GET /third?", ""),
            import_reply("PUT /first?", QUEUE_ATOM),
            import_reply("PUT /third?", QUEUE_ATOM),
        ],
    );
    let result = value(&apply(&["--confirm", "127.0.0.1"]), 0);
    let receipt = &result["items"][0];
    assert_eq!(receipt["created"], 2);
    assert_eq!(receipt["skipped"], 1);
    assert_eq!(
        receipt["rows"],
        serde_json::json!([
            {"target":{"kind":"queue","queue":"first"},"result":"created"},
            {"target":{"kind":"queue","queue":"orders"},"result":"skipped"},
            {"target":{"kind":"queue","queue":"third"},"result":"created"}
        ])
    );
    assert_no_further_write(&listener);
    stale.set_nonblocking(true).unwrap();
    assert_eq!(
        stale.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

fn import_reply(request: &'static str, body: &'static str) -> ManagementReply {
    ManagementReply {
        request,
        etag: None,
        body,
    }
}

#[test]
#[ignore = "requires a disposable native credential store; see docs/cli.md"]
fn loopback_import_denied_lookup_after_review_blocks_all_creates() {
    let (fixture, listener) = management_script(vec![
        import_reply("GET /first?", ""),
        import_reply("GET /denied?", ""),
        import_reply("GET /$namespaceinfo", NAMESPACE_ATOM),
        import_reply("GET /first?", ""),
        import_reply("GET /denied?", SECRET),
    ]);
    let path = fixture.dir.path().join("review.json");
    std::fs::write(
        &path,
        r#"{"sift_export_version":1,"queues":[{"name":"first"},{"name":"denied"}]}"#,
    )
    .unwrap();
    let run = |action| {
        fixture
            .command(&[
                "namespace",
                "import",
                "--file",
                path.to_str().unwrap(),
                action,
            ])
            .output()
            .unwrap()
    };
    let plan = value(&run("--review"), 0);
    assert_eq!(plan["items"][0]["can_apply"], true);
    assert_eq!(plan["items"][0]["rows"][1]["decision"]["state"], "create");
    let failure = value(&run("--apply"), 3);
    assert_eq!(failure["error"]["kind"], "authorization");
    assert_eq!(
        failure["error"]["import_rows"],
        serde_json::json!([
            {"target":{"kind":"queue","queue":"first"},"result":"not_attempted"},
            {"target":{"kind":"queue","queue":"denied"},"result":"not_attempted"}
        ])
    );
    assert_no_further_write(&listener);
}

#[test]
#[ignore = "requires a disposable native credential store; see docs/cli.md"]
fn loopback_import_reports_definite_partial_apply_and_unattempted_rows() {
    let (fixture, listener) = management_script(vec![
        ManagementReply {
            request: "GET /first?",
            etag: None,
            body: "",
        },
        ManagementReply {
            request: "GET /second?",
            etag: None,
            body: "",
        },
        ManagementReply {
            request: "GET /third?",
            etag: None,
            body: "",
        },
        ManagementReply {
            request: "PUT /first?",
            etag: None,
            body: QUEUE_ATOM,
        },
        ManagementReply {
            request: "PUT /second?",
            etag: None,
            body: "",
        },
    ]);
    let input = fixture.dir.path().join("partial.json");
    std::fs::write(
        &input,
        r#"{"sift_export_version":1,"queues":[{"name":"first"},{"name":"second"},{"name":"third"}]}"#,
    )
    .unwrap();
    let output = fixture
        .command(&[
            "namespace",
            "import",
            "--apply",
            "--file",
            input.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    let failure = &value(&output, 6)["error"];
    assert_eq!(failure["import_progress"]["created"], 1);
    let rows = failure["import_rows"].as_array().unwrap();
    assert_eq!(rows[0]["target"]["queue"], "first");
    assert_eq!(rows[0]["result"], "created");
    assert_eq!(rows[1]["target"]["queue"], "second");
    assert_eq!(rows[1]["result"], "denied");
    assert_eq!(rows[2]["target"]["queue"], "third");
    assert_eq!(rows[2]["result"], "not_attempted");
    assert_no_further_write(&listener);
}

#[test]
#[ignore = "requires a disposable native credential store; see docs/cli.md"]
fn loopback_import_deadline_keeps_confirmed_and_unattempted_rows() {
    let (fixture, listener) = management_script(vec![
        ManagementReply {
            request: "GET /first?",
            etag: None,
            body: "",
        },
        ManagementReply {
            request: "GET /unconfirmed?",
            etag: None,
            body: "",
        },
        ManagementReply {
            request: "GET /third?",
            etag: None,
            body: "",
        },
        ManagementReply {
            request: "PUT /first?",
            etag: None,
            body: QUEUE_ATOM,
        },
        ManagementReply {
            request: "PUT /unconfirmed?",
            etag: None,
            body: "",
        },
    ]);
    let file = fixture.dir.path().join("deadline.json");
    std::fs::write(&file, r#"{"sift_export_version":1,"queues":[{"name":"first"},{"name":"unconfirmed"},{"name":"third"}]}"#).unwrap();
    let output = fixture
        .command(&[
            "namespace",
            "import",
            "--apply",
            "--file",
            file.to_str().unwrap(),
            "--timeout-ms",
            "4000",
        ])
        .output()
        .unwrap();
    let envelope = value(&output, 6);
    assert_eq!(
        envelope["error"]["import_rows"],
        serde_json::json!([
            {"target": {"kind": "queue", "queue": "first"}, "result": "created"},
            {"target": {"kind": "queue", "queue": "unconfirmed"}, "result": "unconfirmed"},
            {"target": {"kind": "queue", "queue": "third"}, "result": "not_attempted"},
        ])
    );
    assert_no_further_write(&listener);
}

#[test]
#[ignore = "requires a disposable native credential store; see docs/cli.md"]
fn loopback_import_rejects_invalid_fields_and_noncanonical_names_before_connecting() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let fixture = Fixture::new(&loopback_secret(listener.local_addr().unwrap()));
    let import = fixture.dir.path().join("import.json");
    for contents in [
        r#"{"sift_export_version":1,"queues":[{"name":"orders","max_delivery_count":"many"}]}"#,
        r#"{"sift_export_version":1,"queues":[{"name":"orders "}]}"#,
    ] {
        std::fs::write(&import, contents).unwrap();
        let output = fixture
            .command(&[
                "namespace",
                "import",
                "--apply",
                "--file",
                import.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert_eq!(value(&output, 2)["error"]["kind"], "invalid_input");
    }
    listener.set_nonblocking(true).unwrap();
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

fn custom_default_export() -> sift_mgmt::NamespaceExport {
    sift_mgmt::NamespaceExport {
        subscriptions: vec![sift_mgmt::SubscriptionProperties {
            topic: "events".into(),
            name: "worker".into(),
            ..sift_mgmt::SubscriptionProperties::default()
        }],
        rules: vec![sift_mgmt::RuleProperties {
            topic: "events".into(),
            subscription: "worker".into(),
            name: "$Default".into(),
            filter: sift_mgmt::RuleFilter::False,
            action: None,
        }],
        ..sift_mgmt::NamespaceExport::default()
    }
}

#[test]
#[ignore = "requires an isolated, unlocked Secret Service session; see docs/cli.md"]
fn loopback_import_blocks_a_new_subscription_with_a_custom_default_rule() {
    let mut named_only = custom_default_export();
    named_only.rules[0].name = "named-filter".into();
    for data in [custom_default_export(), named_only] {
        assert_initial_rule_refused(&data);
    }
}

fn assert_initial_rule_refused(data: &sift_mgmt::NamespaceExport) {
    let mut responses = vec![ManagementReply {
        request: "GET /events/subscriptions/worker?",
        etag: None,
        body: "<feed/>",
    }];
    if data.rules[0].name != "$Default" {
        responses.push(import_reply("GET /events/subscriptions/worker/rules?", ""));
    }
    let (fixture, listener) = management_script(responses);
    let input = fixture.dir.path().join("custom-default.json");
    std::fs::write(&input, serde_json::to_vec(data).unwrap()).unwrap();
    let output = fixture
        .command(&[
            "namespace",
            "import",
            "--apply",
            "--file",
            input.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(value(&output, 4)["error"]["kind"], "unsupported");
    assert_no_further_write(&listener);
}

#[test]
#[ignore = "requires an isolated, unlocked Secret Service session; see docs/cli.md"]
fn loopback_import_never_recreates_a_disappeared_subscription_with_a_custom_default() {
    let (fixture, listener) = management_script(vec![
        ManagementReply {
            request: "GET /events/subscriptions/worker?",
            etag: None,
            body: "<entry><title>worker</title><content><SubscriptionDescription/></content></entry>",
        },
        ManagementReply {
            request: "GET /events/subscriptions/worker?",
            etag: None,
            body: "<feed/>",
        },
    ]);
    let input = fixture.dir.path().join("disappeared-subscription.json");
    std::fs::write(
        &input,
        serde_json::to_vec(&custom_default_export()).unwrap(),
    )
    .unwrap();
    let output = fixture
        .command(&[
            "namespace",
            "import",
            "--apply",
            "--file",
            input.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(value(&output, 4)["error"]["kind"], "conflict");
    assert_no_further_write(&listener);
}

#[test]
#[ignore = "requires an isolated, unlocked Secret Service session; see docs/cli.md"]
fn loopback_import_reports_a_known_missing_revision_without_attempting_a_write() {
    let (fixture, listener) = management_script(vec![ManagementReply {
        request: "GET /orders?",
        etag: None,
        body: QUEUE_ATOM,
    }]);
    let input = fixture.dir.path().join("overwrite-queue.json");
    let data = sift_mgmt::NamespaceExport {
        queues: vec![QueueProperties {
            name: "orders".into(),
            ..QueueProperties::default()
        }],
        ..sift_mgmt::NamespaceExport::default()
    };
    std::fs::write(&input, serde_json::to_vec(&data).unwrap()).unwrap();
    let output = fixture
        .command(&[
            "namespace",
            "import",
            "--overwrite",
            "--apply",
            "--file",
            input.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    let result = value(&output, 4);
    assert_eq!(result["error"]["kind"], "unsupported");
    assert_eq!(result["error"]["import_progress"]["updated"], 0);
    assert_no_further_write(&listener);

    let (fixture, listener) = management_script(vec![
        ManagementReply {
            request: "GET /orders?",
            etag: Some("\"observed\""),
            body: QUEUE_ATOM,
        },
        import_reply("PUT /orders?", ""),
    ]);
    std::fs::write(
        &input,
        r#"{"sift_export_version":1,"queues":[{"name":"orders","user_metadata":"requested"}]}"#,
    )
    .unwrap();
    let output = fixture
        .command(&[
            "namespace",
            "import",
            "--overwrite",
            "--apply",
            "--file",
            input.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    let failure = &value(&output, 4)["error"];
    assert_eq!(failure["kind"], "conflict");
    assert_eq!(failure["import_rows"][0]["result"], "conflict");
    assert_no_further_write(&listener);
}

#[test]
#[ignore = "requires an isolated, unlocked Secret Service session; see docs/cli.md"]
fn loopback_import_rejects_misspelled_fields_before_connecting() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let fixture = Fixture::new(&loopback_secret(listener.local_addr().unwrap()));
    let import = fixture.dir.path().join("import.json");
    std::fs::write(
        &import,
        r#"{"sift_export_version":1,"queues":[{"name":"orders","max_delivry_count":3}]}"#,
    )
    .unwrap();
    let output = fixture
        .command(&[
            "namespace",
            "import",
            "--apply",
            "--file",
            import.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(value(&output, 2)["error"]["kind"], "invalid_input");
    listener.set_nonblocking(true).unwrap();
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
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
        vec!["entity", "delete", "--queue", "orders", "--apply"],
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

#[test]
#[ignore = "requires an isolated, unlocked Secret Service session and disposable Floci"]
fn floci_profile_and_topology_lifecycle_use_the_cli_process() {
    let connection_string =
        std::env::var("SIFT_TEST_FLOCI_CONNECTION_STRING").expect("run scripts/with-floci.sh");
    let parsed = NamespaceConnection::parse(&connection_string).unwrap();
    assert!(parsed.use_development_emulator);
    let fixture = Fixture::new(&connection_string);
    let queue = format!("cli-topology-{}", fixture.profile.id.simple());
    // Floci 0.18 does not return strong entity ETags. The disposable
    // container owns cleanup; never fall back to unconditional mutations.
    assert_topology_lifecycle(&fixture, &queue, &parsed.fully_qualified_namespace, false);
}

#[allow(clippy::too_many_lines)] // Verify the same saved profile and queue through the full lifecycle.
fn assert_topology_lifecycle(
    fixture: &Fixture,
    queue: &str,
    host: &str,
    strong_revisions: bool,
) -> std::path::PathBuf {
    let run = |args: &[&str], code| {
        let output = fixture.command(args).output().unwrap();
        value(&output, code)
    };
    let saved = run(
        &["profile", "update", "--environment", "prod", "--apply"],
        0,
    );
    assert_eq!(saved["items"][0]["profile"]["environment"], "prod");
    assert_eq!(
        run(&["profile", "check"], 0)["items"][0]["connection"],
        "verified"
    );
    let create = ["entity", "create", "--queue", queue];
    assert_eq!(run(&create, 0)["items"][0]["applied"], false);
    assert_eq!(
        run(&[create.as_slice(), &["--apply"]].concat(), 2)["error"]["kind"],
        "invalid_input"
    );
    assert_eq!(
        run(
            &[create.as_slice(), &["--apply", "--confirm", queue]].concat(),
            0
        )["items"][0]["queue"],
        queue
    );

    let conditional = |args: &[&str]| {
        let response = run(args, if strong_revisions { 0 } else { 4 });
        if !strong_revisions {
            assert_eq!(response["error"]["kind"], "unsupported");
            assert!(
                response["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("strong revision")
            );
        }
    };
    let before = run(&["entity", "get", "--queue", queue], 0);
    let input = fixture.dir.path().join("update.json");
    std::fs::write(
        &input,
        r#"{"user_metadata":"from CLI","max_delivery_count":7}"#,
    )
    .unwrap();
    conditional(&[
        "entity",
        "update",
        "--queue",
        queue,
        "--file",
        input.to_str().unwrap(),
        "--apply",
        "--confirm",
        queue,
    ]);
    let entity = &run(&["entity", "get", "--queue", queue], 0)["items"][0];
    if strong_revisions {
        assert_eq!(entity["description"]["max_delivery_count"], 7);
        assert_eq!(entity["description"]["user_metadata"], "from CLI");
    } else {
        assert_eq!(entity["description"], before["items"][0]["description"]);
    }
    assert_eq!(entity["description"]["requires_session"], false);

    let topic = format!("{queue}-topic");
    run(
        &[
            "entity",
            "create",
            "--topic",
            &topic,
            "--apply",
            "--confirm",
            &topic,
        ],
        0,
    );
    let subscription = ["--topic", &topic, "--subscription", "workers"];
    run(
        &[
            &["entity", "create"][..],
            &subscription,
            &["--apply", "--confirm", "workers"],
        ]
        .concat(),
        0,
    );
    let sub = run(&[&["entity", "get"][..], &subscription].concat(), 0);
    assert_eq!(sub["items"][0]["description"]["topic"], topic);

    let export = fixture.dir.path().join("namespace.json");
    let path = export.to_str().unwrap();
    run(&["namespace", "export", "--file", path], 0);
    let snapshot: sift_mgmt::NamespaceExport =
        serde_json::from_slice(&std::fs::read(&export).unwrap()).unwrap();
    assert!(snapshot.queues.iter().any(|saved| saved.name == queue
        && entity["description"]["max_delivery_count"] == saved.max_delivery_count));
    assert!(
        snapshot
            .subscriptions
            .iter()
            .any(|saved| saved.topic == topic && saved.name == "workers")
    );
    let import = run(
        &[
            "namespace",
            "import",
            "--file",
            path,
            "--apply",
            "--confirm",
            host,
        ],
        0,
    );
    assert!(import["items"][0]["skipped"].as_u64().unwrap() >= 3);
    assert_eq!(import["items"][0]["created"], 0);
    assert_eq!(import["items"][0]["updated"], 0);
    conditional(
        &[
            &["entity", "delete"][..],
            &subscription,
            &["--apply", "--confirm", "workers"],
        ]
        .concat(),
    );
    conditional(&[
        "entity",
        "delete",
        "--topic",
        &topic,
        "--apply",
        "--confirm",
        &topic,
    ]);
    conditional(&[
        "entity",
        "delete",
        "--queue",
        queue,
        "--apply",
        "--confirm",
        queue,
    ]);
    if strong_revisions {
        let removed = run(&["entity", "get", "--queue", queue], 4);
        assert_eq!(removed["error"]["kind"], "not_found");
    } else {
        let retained = run(&["entity", "get", "--queue", queue], 0);
        assert_eq!(retained["items"][0]["description"], entity["description"]);
        let retained = run(&[&["entity", "get"][..], &subscription].concat(), 0);
        assert_eq!(
            retained["items"][0]["description"],
            sub["items"][0]["description"]
        );
    }
    export
}
