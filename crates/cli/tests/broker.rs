#![cfg(any(target_os = "linux", windows))]
#![allow(clippy::unwrap_used)] // Test fixtures fail at the assertion site.

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{SocketAddr, TcpListener};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Once, mpsc};
use std::time::{Duration, Instant};

use peek_peer::NS;
use serde_json::{Value, json};
use sift_backend::{
    Command as BrokerCommand, Disposition, EntityPath, Event, HeldDelivery, LockAction,
    LockOutcome, MessageSource, ReceiveMode,
};
use sift_core::config::{AppConfig, NamespaceProfile, ProfileEnvironment};
use sift_core::connection::NamespaceConnection;
use sift_core::message::{OutboundMessage, PropertyValue};
use sift_core::secrets::{KeyringStore, SecretKind, SecretRef, SecretStore, SecretString};
use sift_mgmt::{ManagementClient, QueueProperties};

const WAIT: Duration = Duration::from_secs(20);
const PROFILE: &str = "Sift CLI fixture";
const SECRET: &str = "cli-secret-canary";
static INITIALIZE_VAULT: Once = Once::new();

#[path = "support/executable.rs"]
mod executable;
#[path = "support/peek_peer.rs"]
mod peek_peer;
#[path = "support/publish_peer.rs"]
mod publish_peer;
#[path = "support/replay_wire.rs"]
mod replay_wire;
#[path = "support/vault_free_publish.rs"]
mod vault_free_publish;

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
        profile.endpoint = Some(NamespaceConnection::parse(secret).unwrap().endpoint);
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
        let mut command = executable::command();
        command
            .args(args)
            .args(["--profile", PROFILE])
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
    let child = {
        let mut child = child;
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
    };
    let start = Instant::now();
    assert_eq!(
        value(&child.wait_with_output().unwrap(), 130)["error"]["kind"],
        "cancelled"
    );
    assert!(start.elapsed() < Duration::from_secs(6));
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
