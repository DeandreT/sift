#[path = "lock_session_peer.rs"]
mod lock_session_peer;

use std::process::{Child, ChildStdin};

use serde_json::json;

use super::*;

const BODY: &str = "not printed unless requested";
const STDIO_WAIT: Duration = Duration::from_secs(75);

struct Stdio {
    child: Child,
    stdin: Option<ChildStdin>,
    output: mpsc::Receiver<Value>,
}

impl Stdio {
    fn open(fixture: &Fixture, queue: &str) -> Self {
        Self::open_with(fixture, queue, &[])
    }

    fn open_with(fixture: &Fixture, queue: &str, extra: &[&str]) -> Self {
        Self::spawn(Self::command(fixture, queue, extra))
    }

    fn command(fixture: &Fixture, queue: &str, extra: &[&str]) -> Command {
        let mut command = fixture.command(&["session", "stdio", "--queue", queue]);
        command
            .args(["--timeout-ms", "60000"])
            .args(extra)
            .stdin(StdioPipe::piped());
        command
    }

    fn spawn(command: Command) -> Self {
        Self::spawn_reading(command, usize::MAX)
    }

    fn spawn_reading(mut command: Command, max_records: usize) -> Self {
        let mut child = command.spawn().expect("start CLI");
        let stdin = child.stdin.take();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let (sender, output) = mpsc::sync_channel(8);
        std::thread::spawn(move || {
            for line in stdout.lines().take(max_records) {
                let line = line.expect("read CLI record");
                assert_no_canaries(&line);
                let record = serde_json::from_str(&line).expect("valid CLI JSON record");
                if sender.send(record).is_err() {
                    break;
                }
            }
        });
        let session = Self {
            child,
            stdin,
            output,
        };
        assert_eq!(session.read()["type"], "item");
        let ready = session.read();
        assert_eq!(ready["command"], "session.stdio");
        assert_eq!(ready["status"], "ok");
        session
    }

    fn send_request(&mut self, id: u32, command: &str, args: Value) {
        let mut request = json!({"schema_version": 1, "request_id": id, "command": command});
        if !args.is_null() {
            request["args"] = args;
        }
        writeln!(self.stdin.as_mut().unwrap(), "{request}").unwrap();
    }

    fn request(&mut self, id: u32, command: &str, args: Value) -> (Vec<Value>, Value) {
        self.send_request(id, command, args);
        let mut items = Vec::new();
        loop {
            let record = self.read();
            assert_eq!(record["request_id"], id);
            assert_eq!(record["command"], command);
            if record["type"] == "status" {
                assert_eq!(record["count"], items.len());
                return (items, record);
            }
            assert_eq!(record["type"], "item");
            items.push(record["item"].clone());
        }
    }

    fn finish(mut self) {
        self.stdin.take();
        let close = self.read();
        assert_eq!(close["command"], "session.close");
        assert_eq!(close["status"], "ok");
        self.expect_exit(0);
    }

    fn expect_close_error(self, code: i32, kind: &str) {
        let status = self.read();
        assert_eq!(status["command"], "session.close");
        assert_eq!(status["error"]["kind"], kind);
        self.expect_exit(code);
    }

    fn expect_exit(mut self, code: i32) {
        assert!(matches!(
            self.output.recv_timeout(STDIO_WAIT),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ));
        let mut diagnostics = String::new();
        self.child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut diagnostics)
            .unwrap();
        assert_no_canaries(&diagnostics);
        assert_eq!(
            self.child.wait().unwrap().code(),
            Some(code),
            "{diagnostics}"
        );
    }

    fn read(&self) -> Value {
        self.output
            .recv_timeout(STDIO_WAIT)
            .expect("bounded CLI result")
    }
}

impl Drop for Stdio {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[test]
#[ignore = "requires an isolated credential store"]
fn loopback_stdio_bounds_idle_lifetime_and_rejects_incomplete_input() {
    for (stop, code, kind) in [
        ("timeout", 5, "timeout"),
        ("incomplete", 2, "invalid_input"),
    ] {
        let (addr, probe) = http_fixture(Some(("200 OK", NS)));
        let fixture = Fixture::new(&loopback_secret(addr));
        #[cfg(unix)]
        if stop == "incomplete" {
            use std::os::unix::fs::PermissionsExt as _;

            std::fs::set_permissions(
                fixture.dir.path().join("config.toml.lock"),
                std::fs::Permissions::from_mode(0o444),
            )
            .unwrap();
        }
        let mut owner = if stop == "timeout" {
            Stdio::open_with(&fixture, "orders", &["--lifetime-ms", "30000"])
        } else {
            Stdio::open(&fixture, "orders")
        };
        assert!(
            probe
                .recv_timeout(WAIT)
                .unwrap()
                .starts_with("GET /$namespaceinfo")
        );
        if stop == "incomplete" {
            write!(owner.stdin.as_mut().unwrap(), "{SECRET}").unwrap();
            owner.stdin.take();
        }
        owner.expect_close_error(code, kind);
    }
}

#[cfg(unix)]
#[test]
#[ignore = "requires a private unlocked Secret Service session"]
fn loopback_stdio_closes_on_sigterm() {
    let (addr, probe) = http_fixture(Some(("200 OK", NS)));
    let fixture = Fixture::new(&loopback_secret(addr));
    let owner = Stdio::open(&fixture, "orders");
    assert!(
        probe
            .recv_timeout(WAIT)
            .unwrap()
            .starts_with("GET /$namespaceinfo")
    );
    assert!(
        Command::new("kill")
            .args(["-TERM", &owner.child.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    owner.expect_close_error(130, "cancelled");
}

use std::process::Stdio as StdioPipe;

fn assert_no_canaries(output: &str) {
    assert!(!output.contains(SECRET));
    assert!(!output.contains("SharedAccessKey"));
    assert!(!output.contains(BODY));
}

struct Queue {
    runtime: tokio::runtime::Runtime,
    management: ManagementClient,
    name: String,
    fixture: Fixture,
}

impl Queue {
    fn expect_counts(&self, active: i64, dead_letter: i64) {
        wait_counts(
            || {
                let queue = self
                    .runtime
                    .block_on(self.management.get_queue(&self.name))
                    .unwrap();
                let counts = queue.runtime.count_details;
                (counts.active, counts.dead_letter)
            },
            (active, dead_letter),
        );
    }

    fn seeded() -> Self {
        Self::new(None, 2)
    }

    fn new(environment: Option<ProfileEnvironment>, count: u32) -> Self {
        let secret =
            std::env::var("SIFT_TEST_FLOCI_CONNECTION_STRING").expect("run scripts/with-floci.sh");
        let parsed = NamespaceConnection::parse(&secret).unwrap();
        assert!(parsed.use_development_emulator);
        let fixture = Fixture::new_in_environment(&secret, environment);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let management = ManagementClient::new(&parsed).unwrap();
        let name = format!("sift-test-lock-cli-{}", fixture.profile.id.simple());
        runtime
            .block_on(management.create_queue(&QueueProperties {
                name: name.clone(),
                ..QueueProperties::default()
            }))
            .expect("create isolated queue");
        let queue = Self {
            runtime,
            management,
            name,
            fixture,
        };
        if count == 0 {
            return queue;
        }
        let (backend, events) = sift_backend::spawn(Arc::new(|| {}));
        let ns = queue.fixture.profile.id;
        let connect = backend.next_request();
        backend.send(BrokerCommand::Connect {
            req: connect,
            profile: queue.fixture.profile.clone(),
            secret: SecretString::from(secret),
        });
        assert!(matches!(events.recv_timeout(WAIT).unwrap(),
            Event::Connected { req, ns: actual, result: Ok(_) } if req == connect && actual == ns));
        let send = backend.next_request();
        backend.send(BrokerCommand::SendMessages {
            req: send,
            ns,
            target: EntityPath::Queue(queue.name.clone()),
            messages: (1..=count)
                .map(|id| OutboundMessage {
                    body: BODY.into(),
                    message_id: Some(format!("lock-fixture-{id}")),
                    ..OutboundMessage::default()
                })
                .collect(),
        });
        assert!(matches!(events.recv_timeout(WAIT).unwrap(),
            Event::Sent { req, ns: actual, result: Ok(_), .. } if req == send && actual == ns));
        backend.send(BrokerCommand::Shutdown);
        queue
    }
}

impl Drop for Queue {
    fn drop(&mut self) {
        let _ = self
            .runtime
            .block_on(self.management.delete_queue(&self.name));
    }
}

#[test]
#[ignore = "requires an isolated credential store and disposable Floci"]
fn floci_stdio_owns_delivery_across_requests_and_releases_on_eof() {
    let queue = Queue::seeded();
    let mut owner = Stdio::open(&queue.fixture, &queue.name);
    let (items, refusal) = owner.request(
        1,
        "message.receive",
        json!({
            "limit": 1, "approval": {"apply": false},
        }),
    );
    assert_eq!(items, [] as [Value; 0]);
    assert_eq!(refusal["error"]["kind"], "invalid_input");
    let (received, status) = owner.request(
        2,
        "message.receive",
        json!({
            "limit": 1, "approval": {"apply": true},
        }),
    );
    assert_eq!(status["status"], "ok");
    assert_eq!(received.len(), 1);
    assert!(received[0].get("payload").is_none());
    assert!(received[0].get("lock_token").is_none());
    let handle = received[0]["handle"].as_str().unwrap();
    let mut foreign = Stdio::open(&queue.fixture, &queue.name);
    let settle = json!({
        "handles": [handle], "disposition": "complete", "approval": {"apply": true},
    });
    let (items, refusal) = foreign.request(1, "message.settle", settle.clone());
    assert_eq!(items, [] as [Value; 0]);
    assert_eq!(refusal["error"]["kind"], "invalid_input");
    foreign.finish();

    let (renewed, status) = owner.request(
        3,
        "message.renew",
        json!({
            "handles": [handle], "approval": {"apply": true},
        }),
    );
    assert_eq!(status["status"], "ok");
    assert_eq!(renewed[0]["outcome"], "renewed");
    assert!(renewed[0]["locked_until"].is_string());

    let (settled, status) = owner.request(4, "message.settle", settle.clone());
    assert_eq!(status["status"], "ok");
    assert_eq!(settled[0]["outcome"], "submitted");
    assert_eq!(
        owner.request(5, "message.settle", settle).1["status"],
        "error"
    );
    let (last, status) = owner.request(
        6,
        "message.receive",
        json!({
            "limit": 1, "approval": {"apply": true},
        }),
    );
    assert_eq!(status["status"], "ok");
    assert_eq!(last[0]["message_id"], "lock-fixture-2");
    let locked_until = time::OffsetDateTime::parse(
        last[0]["locked_until"].as_str().unwrap(),
        &time::format_description::well_known::Rfc3339,
    )
    .unwrap();
    owner.finish();

    // Floci may retain an unsettled delivery until its original deadline even
    // after the owning receiver has closed.
    if let Ok(remaining) = Duration::try_from(locked_until - time::OffsetDateTime::now_utc()) {
        assert!(
            remaining <= Duration::from_secs(70),
            "unexpected fixture lock"
        );
        std::thread::sleep(remaining + Duration::from_secs(1));
    }
    let completed_after_eof = queue
        .fixture
        .command(&[
            "message",
            "receive-and-settle",
            "--queue",
            &queue.name,
            "--limit",
            "1",
            "--apply",
            "--disposition",
            "complete",
        ])
        .output()
        .unwrap();
    assert_no_canaries(std::str::from_utf8(&completed_after_eof.stdout).unwrap());
    let outcome = value(&completed_after_eof, 0);
    assert_eq!(outcome["count"], 1, "{outcome}");
    assert_eq!(outcome["items"][0]["message_id"], "lock-fixture-2");
    assert_eq!(outcome["items"][0]["outcome"], "submitted");
    assert!(outcome["items"][0].get("handle").is_none());
    let peek = queue
        .fixture
        .command(&["message", "peek", "--queue", &queue.name, "--limit", "1"])
        .output()
        .unwrap();
    assert_eq!(value(&peek, 0)["count"], 0);
}

fn dead_letter_replay_source(origin: &Queue) {
    origin.expect_counts(1, 0);
    eprintln!("sift-replay: dead-letter");
    let dead_letter = origin
        .fixture
        .command(&[
            "message",
            "receive-and-settle",
            "--queue",
            &origin.name,
            "--limit",
            "1",
            "--apply",
            "--confirm-source",
            &origin.name,
            "--disposition",
            "dead-letter",
            "--reason",
            "fixture",
            "--description",
            "move to this queue's normal DLQ",
        ])
        .output()
        .unwrap();
    assert_eq!(value(&dead_letter, 0)["items"][0]["outcome"], "submitted");
    // A submitted disposition is not a visibility barrier. Observe the
    // transition without repeating the settlement or acquiring another lock.
    origin.expect_counts(0, 1);
}

#[test]
#[ignore = "requires an isolated credential store and disposable Floci"]
fn floci_stdio_replay_uses_selected_dlq_handle_and_the_shared_receipt() {
    eprintln!("sift-replay: seed");
    let origin = Queue::new(Some(ProfileEnvironment::Prod), 1);
    let destination = Queue::new(None, 0);
    let alternate = Fixture::new(&std::env::var("SIFT_TEST_FLOCI_CONNECTION_STRING").unwrap());
    let profile_path = origin.fixture.dir.path().join("config.toml");
    let mut config = AppConfig::load_from(&profile_path).unwrap();
    let mut replay_profile = alternate.profile.clone();
    replay_profile.name = "Replay destination".into();
    config.upsert_profile(replay_profile.clone());
    config.save_to(&profile_path).unwrap();
    dead_letter_replay_source(&origin);
    eprintln!("sift-replay: receive");
    let mut owner = Stdio::open_with(&origin.fixture, &origin.name, &["--source", "dead-letter"]);
    let approval = json!({"apply": true, "confirm_source": origin.name});
    let (locked, status) = owner.request(
        1,
        "message.receive",
        json!({"limit": 1, "approval": approval}),
    );
    assert_eq!(status["status"], "ok");
    assert_eq!(locked.len(), 1);
    assert_eq!(locked[0]["message_id"], "lock-fixture-1");
    eprintln!("sift-replay: preview");
    let mut replay = json!({
        "handles": [locked[0]["handle"]], "mode": "copy",
        "destination": {"queue": destination.name},
    });
    assert_eq!(
        owner.request(2, "message.replay", replay.clone()).0[0]["effect"],
        "preview"
    );
    replay["approval"] = approval;
    replay["destination_profile"] = json!(replay_profile.id);
    eprintln!("sift-replay: routed-copy");
    assert_eq!(
        owner.request(3, "message.replay", replay.clone()).0[0]["effect"],
        "confirmed"
    );
    destination.expect_counts(1, 0);
    assert_eq!(peek_count(&destination), 1);
    eprintln!("sift-replay: changed-profile");
    replay_profile.environment = Some(ProfileEnvironment::Prod);
    let replacement = loopback_secret("127.0.0.1:1".parse().unwrap());
    replay_profile.endpoint = Some(NamespaceConnection::parse(&replacement).unwrap().endpoint);
    replay_profile.mark_credential_changed();
    KeyringStore
        .set(
            &alternate.profile.secret_ref().unwrap(),
            &SecretString::from(replacement),
        )
        .unwrap();
    config.upsert_profile(replay_profile);
    config.save_to(&profile_path).unwrap();
    assert_eq!(
        owner.request(4, "message.replay", replay.clone()).1["error"]["kind"],
        "authorization"
    );
    assert_eq!(peek_count(&destination), 1);
    replay
        .as_object_mut()
        .unwrap()
        .remove("destination_profile");
    eprintln!("sift-replay: confirmation");
    assert_eq!(
        owner.request(5, "message.replay", replay.clone()).1["error"]["kind"],
        "authorization"
    );
    assert_eq!(peek_count(&destination), 1);

    replay["confirm_destination"] = json!(destination.name);
    eprintln!("sift-replay: copy");
    let (copy, status) = owner.request(6, "message.replay", replay.clone());
    assert_eq!(status["status"], "ok");
    assert_eq!(copy[0]["effect"], "confirmed");
    assert_eq!(copy[0]["source_effect"], "untouched");
    assert_eq!(copy[0]["sequence_number"], locked[0]["sequence_number"]);
    assert!(copy[0].get("lock_token").is_none());
    assert!(copy[0].get("payload").is_none());
    replay["mode"] = json!("move");
    eprintln!("sift-replay: move");
    let (moved, status) = owner.request(7, "message.replay", replay.clone());
    assert_eq!(status["error"]["kind"], "partial_or_unknown");
    assert_eq!(moved[0]["effect"], "confirmed");
    assert_eq!(moved[0]["source_effect"], "submitted");
    assert_ne!(moved[0]["destination_id"], copy[0]["destination_id"]);
    eprintln!("sift-replay: consumed");
    assert_eq!(
        owner.request(8, "message.replay", replay).1["error"]["kind"],
        "invalid_input"
    );
    owner.finish();
    eprintln!("sift-replay: destination");
    destination.expect_counts(3, 0);
    assert_eq!(peek_count(&destination), 3);
}

fn peek_count(queue: &Queue) -> Value {
    let peek = queue
        .fixture
        .command(&["message", "peek", "--queue", &queue.name, "--limit", "4"])
        .output()
        .unwrap();
    value(&peek, 0)["count"].clone()
}
