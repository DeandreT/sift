#![allow(clippy::unwrap_used)] // Fail at the fixture assertion.

#[path = "support/executable.rs"]
mod executable;

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};

const WAIT: Duration = Duration::from_secs(15);
const CONFIG: &str = "sandbox-config-canary is not TOML !";
const NO_ROWS: [Value; 0] = [];

fn offline(config: &Path) -> Command {
    let mut command = executable::command();
    command
        .env("SIFT_CONFIG_DIR", config)
        .env("AZURE_CONFIG_DIR", config)
        .env("XDG_RUNTIME_DIR", config)
        .env("PATH", config)
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .env_remove("SSH_AUTH_SOCK");
    command
}

struct Sandbox {
    child: Child,
    input: ChildStdin,
    output: mpsc::Receiver<Value>,
    config: tempfile::TempDir,
    id: u32,
}

impl Sandbox {
    fn open(queue: &str, options: &[&str]) -> Self {
        let config = tempfile::tempdir().unwrap();
        std::fs::write(config.path().join("config.toml"), CONFIG).unwrap();
        let mut command = offline(config.path());
        command.args(["demo", "stdio", "--queue", queue]);
        if !options.contains(&"--lifetime-ms") {
            command.args(["--lifetime-ms", "30000"]);
        }
        let mut child = command
            .args(options)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let (sender, output) = mpsc::sync_channel(8);
        std::thread::spawn(move || {
            for line in stdout.lines() {
                let line = line.unwrap();
                assert!(!line.contains("canary"));
                assert!(!line.contains("lock_token"));
                if sender.send(serde_json::from_str(&line).unwrap()).is_err() {
                    break;
                }
            }
        });
        let sandbox = Self {
            child,
            input,
            output,
            config,
            id: 0,
        };
        let ready = sandbox.reply("demo.stdio", None, None);
        assert_eq!(ready[0]["simulated"], true);
        assert_eq!(ready[0]["max_outstanding_deliveries"], 32);
        sandbox
    }

    fn reply(&self, command: &str, id: Option<u32>, error: Option<&str>) -> Vec<Value> {
        let mut items = Vec::new();
        loop {
            let record = self.output.recv_timeout(WAIT).unwrap();
            assert_eq!(record["schema_version"], 1);
            assert_eq!(record["command"], command);
            assert_eq!(record["request_id"], json!(id));
            if record["type"] == "status" {
                assert_eq!(record["count"], items.len());
                if let Some(kind) = error {
                    assert_eq!(record["error"]["kind"], kind, "{record}");
                } else {
                    assert_eq!(record["status"], "ok", "{record}");
                }
                return items;
            }
            assert_eq!(record["type"], "item");
            items.push(record["item"].clone());
        }
    }

    fn request(&mut self, command: &str, args: Value, error: Option<&str>) -> Vec<Value> {
        self.id += 1;
        let mut request = json!({"schema_version": 1, "request_id": self.id, "command": command});
        if !args.is_null() {
            request["args"] = args;
        }
        writeln!(self.input, "{request}").unwrap();
        self.reply(command, Some(self.id), error)
    }

    fn ok(&mut self, command: &str, args: Value) -> Vec<Value> {
        self.request(command, args, None)
    }

    fn peek(&mut self, entity: Value, source: &str, from: &str) -> Vec<Value> {
        let mut args = json!({"source": source, "from_sequence": from, "limit": 8});
        args["entity"] = entity;
        self.ok("demo.message.peek", args)
    }

    fn finish(mut self, code: i32) {
        assert!(matches!(
            self.output.recv_timeout(WAIT),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ));
        assert_eq!(self.child.wait().unwrap().code(), Some(code));
        let mut stderr = String::new();
        std::io::Read::read_to_string(&mut self.child.stderr.take().unwrap(), &mut stderr).unwrap();
        assert!(stderr.is_empty(), "{stderr}");
        assert_eq!(std::fs::read_dir(self.config.path()).unwrap().count(), 1);
        assert_eq!(
            std::fs::read_to_string(self.config.path().join("config.toml")).unwrap(),
            CONFIG
        );
    }

    fn close(mut self) {
        self.ok("session.close", Value::Null);
        self.finish(0);
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn subscription(name: &str) -> Value {
    json!({"kind": "subscription", "topic": "order-events", "subscription": name})
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one continuous replay and reset transcript"
)]
fn copy_and_move_follow_public_topic_rules_and_reset() {
    let options = ["--source", "dead-letter", "--events", "1"];
    let mut sandbox = Sandbox::open("orders", &options);
    let before = sandbox.peek(Value::Null, "dead-letter", "701");
    assert_eq!(before.len(), 2);
    assert_eq!(before[0]["sequence_number"], "701");
    assert!(before[0].get("payload").is_none());
    assert_eq!(
        sandbox.peek(Value::Null, "transfer-dead-letter", "801")[0]["sequence_number"],
        "801"
    );
    let existing = offline(sandbox.config.path())
        .args([
            "demo",
            "message",
            "peek",
            "--queue",
            "orders",
            "--source",
            "dead-letter",
            "--from-sequence",
            "701",
            "--limit",
            "8",
            "--events",
            "1",
        ])
        .output()
        .unwrap();
    assert!(existing.status.success());
    let existing: Value = serde_json::from_slice(&existing.stdout).unwrap();
    assert_eq!(existing["items"], json!(before));
    assert_eq!(
        sandbox.peek(subscription("fulfillment"), "main", "1001"),
        NO_ROWS
    );

    let held = sandbox.ok(
        "message.receive",
        json!({
            "limit": 2, "include_payload": true, "approval": {"apply": true},
        }),
    );
    let item = &held[0];
    let handle = &item["handle"];
    assert_eq!(item["sequence_number"], "701");
    assert_eq!(item["simulated"], true);
    let mut replay = json!({
        "handles": [handle], "mode": "copy", "destination": {"topic": "order-events"},
        "patch": {"ttl_ms": 180_125, "application_properties": [
            ["schemaVersion", {"type":"string","value":"3"}],
            ["eventType", {"type":"string","value":"order.completed"}]
        ]},
    });
    let preview = sandbox.ok("message.replay", replay.clone());
    assert_eq!(preview[0]["effect"], "preview");
    assert_eq!(
        sandbox.peek(subscription("fulfillment"), "main", "1001"),
        NO_ROWS
    );

    replay["approval"] = json!({"apply": true});
    replay["destination_profile"] = json!("profile-canary");
    sandbox.request("message.replay", replay.clone(), Some("invalid_input"));
    replay
        .as_object_mut()
        .unwrap()
        .remove("destination_profile");
    let copied = sandbox.ok("message.replay", replay);
    assert_eq!(copied[0]["effect"], "simulated");
    assert_eq!(copied[0]["source_effect"], "untouched");
    let one = sandbox.ok(
        "demo.message.peek",
        json!({
            "entity": subscription("fulfillment"), "from_sequence": "1001", "limit": 1,
            "include_payload": true,
        }),
    );
    assert_eq!(one[0]["message_id"], copied[0]["destination_id"]);
    assert_eq!(one[0]["payload"], item["payload"]);
    assert_eq!(
        one[0]["time_to_live"],
        json!({"seconds":"180", "nanoseconds":125_000_000})
    );
    assert_eq!(
        sandbox
            .peek(subscription("analytics"), "main", "1001")
            .len(),
        1
    );
    assert_eq!(
        sandbox.peek(subscription("notifications"), "main", "1001"),
        NO_ROWS
    );
    assert_eq!(sandbox.peek(Value::Null, "dead-letter", "701").len(), 2);

    let moved = sandbox.ok(
        "message.replay",
        json!({
            "handles": [handle, held[1]["handle"]], "mode": "move",
            "destination": {"queue": "payment-capture"}, "approval": {"apply": true},
        }),
    );
    assert_eq!(moved.len(), 2);
    assert!(
        moved
            .iter()
            .all(|item| item["effect"] == "simulated" && item["source_effect"] == "simulated")
    );
    assert_eq!(sandbox.peek(Value::Null, "dead-letter", "701"), NO_ROWS);
    let target = json!({"kind": "queue", "queue": "payment-capture"});
    let destination = sandbox.peek(target.clone(), "main", "1001");
    assert_eq!(destination.len(), 2);
    assert_eq!(destination[0]["dead_letter_reason"], Value::Null);
    sandbox.request(
        "message.renew",
        json!({
            "handles": [handle], "approval": {"apply": true},
        }),
        Some("invalid_input"),
    );
    sandbox.close();

    let mut reset = Sandbox::open("orders", &options);
    assert_eq!(reset.peek(Value::Null, "dead-letter", "701"), before);
    assert_eq!(reset.peek(target, "main", "1001"), NO_ROWS);
    reset.close();
}

#[test]
fn held_actions_refuse_foreign_handles_and_track_deferred_and_dead_letter_state() {
    let mut owner = Sandbox::open("billing-retry", &[]);
    let mut foreign = Sandbox::open("billing-retry", &[]);
    let before = owner.peek(Value::Null, "main", "201");
    owner.request(
        "message.receive",
        json!({"limit": 33, "approval": {"apply": true}}),
        Some("invalid_input"),
    );
    let rows = owner.ok(
        "message.receive",
        json!({"limit": 1, "approval": {"apply": true}}),
    );
    let first = &rows[0];
    let handle = &first["handle"];
    let complete =
        json!({"handles": [handle], "disposition": "complete", "approval": {"apply": true}});
    foreign.request("message.settle", complete, Some("invalid_input"));
    assert_eq!(foreign.peek(Value::Null, "main", "201"), before);
    foreign.close();

    let renewed = owner.ok(
        "message.renew",
        json!({"handles": [handle], "approval": {"apply": true}}),
    );
    assert_eq!(renewed[0]["outcome"], "renewed");
    assert_ne!(renewed[0]["locked_until"], first["locked_until"]);
    let defer = json!({"handles": [handle], "disposition": "defer", "approval": {"apply": true}});
    owner.ok("message.settle", defer.clone());
    owner.request("message.settle", defer, Some("invalid_input"));
    assert_eq!(
        owner.peek(Value::Null, "main", "201")[0]["state"],
        "deferred"
    );
    let deferred = owner.ok(
        "message.receive_deferred",
        json!({
            "sequence_numbers": ["201", "203"], "approval": {"apply": true},
        }),
    );
    assert_eq!(deferred.len(), 2);
    let held = deferred
        .iter()
        .find(|row| row["sequence_number"] == "201")
        .unwrap();
    assert_ne!(held["handle"], *handle);
    let settled = owner.ok(
        "message.settle",
        json!({
            "handles": [held["handle"]], "disposition": "dead-letter",
            "reason": "fixture", "description": "sandbox", "approval": {"apply": true},
        }),
    );
    assert_eq!(settled[0]["outcome"], "simulated");
    assert_eq!(
        owner.peek(Value::Null, "dead-letter", "201")[0]["dead_letter_reason"],
        "fixture"
    );
    let remaining = owner.ok(
        "message.receive",
        json!({"limit": 1, "approval": {"apply": true}}),
    );
    assert_eq!(remaining[0]["sequence_number"], "202");
    owner.ok("message.settle", json!({
        "handles": [remaining[0]["handle"]], "disposition": "abandon", "approval": {"apply": true},
    }));
    let redelivery = owner.ok(
        "message.receive",
        json!({"limit": 1, "approval": {"apply": true}}),
    );
    assert_eq!(redelivery[0]["sequence_number"], "202");
    assert_ne!(redelivery[0]["handle"], remaining[0]["handle"]);
    assert_eq!(redelivery[0]["delivery_count"], 2);
    owner.ok("message.settle", json!({
        "handles": [redelivery[0]["handle"]], "disposition": "complete", "approval": {"apply": true},
    }));
    assert!(
        owner
            .peek(Value::Null, "main", "202")
            .iter()
            .all(|row| row["sequence_number"] != "202")
    );
    owner.close();
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one lease across state changes and settlement"
)]
fn sessions_keep_local_ownership_and_reset_on_release_and_expiry() {
    let mut sandbox = Sandbox::open("session-work", &[]);
    let before = sandbox.peek(Value::Null, "main", "301");
    sandbox.request(
        "message.receive",
        json!({"limit": 1, "approval": {"apply": true}}),
        Some("invalid_input"),
    );
    let approve = json!({"limit": 1, "approval": {"apply": true}});
    for id in ["invalid\nsession".to_owned(), "é".repeat(129)] {
        let mut invalid = approve.clone();
        invalid["session_id"] = json!(id);
        sandbox.request("session.accept", invalid, Some("invalid_input"));
    }
    let accepted = sandbox.ok("session.accept", approve.clone());
    let handle = &accepted[0]["session_handle"];
    assert_eq!(accepted[0]["session_id"], "order-1042");
    assert_eq!(accepted[0]["kind"], "session_lease");
    assert_eq!(accepted[1]["kind"], "message");
    assert!(accepted[1].get("handle").is_none());
    sandbox.request("session.accept", approve.clone(), Some("invalid_input"));

    let read = json!({"session_handle": handle, "include_payload": true});
    let seeded = STANDARD.encode(br#"{"status":"processing","attempt":2}"#);
    assert_eq!(
        sandbox.ok("session.state_read", read.clone())[0]["payload"]["data"],
        seeded
    );
    let mut set = json!({"session_handle": handle, "data_base64": "AP9M"});
    assert_eq!(
        sandbox.ok("session.state_set", set.clone())[0]["outcome"],
        "preview"
    );
    assert_eq!(
        sandbox.ok("session.state_read", read.clone())[0]["payload"]["data"],
        seeded
    );
    set["approval"] = json!({"apply": true});
    assert_eq!(
        sandbox.ok("session.state_set", set.clone())[0]["outcome"],
        "simulated"
    );
    assert_eq!(
        sandbox.ok("session.state_read", read.clone())[0]["payload"]["data"],
        "AP9M"
    );
    let redacted = sandbox.ok("session.state_read", json!({"session_handle": handle}));
    assert!(redacted[0].get("payload").is_none());
    set["data_base64"] = json!("");
    sandbox.ok("session.state_set", set);
    let empty = sandbox.ok("session.state_read", read.clone());
    assert_eq!(empty[0]["state"], "present");
    assert_eq!(empty[0]["size_bytes"], 0);
    sandbox.ok(
        "session.state_clear",
        json!({"session_handle": handle, "approval": {"apply": true}}),
    );
    assert_eq!(
        sandbox.ok("session.state_read", read.clone())[0]["state"],
        "missing"
    );

    let held = sandbox.ok(
        "session.receive_deferred",
        json!({
            "session_handle": handle, "sequence_numbers": ["307"], "approval": {"apply": true},
        }),
    );
    assert_eq!(held[0]["sequence_number"], "307");
    let lease = json!({"session_handle": handle, "approval": {"apply": true}});
    let renewed = sandbox.ok("session.renew", lease.clone());
    assert_ne!(renewed[0]["locked_until"], accepted[0]["locked_until"]);
    let mut complete = json!({
        "session_handle": handle, "handle": held[0]["handle"],
        "disposition": "complete", "approval": {"apply": true},
    });
    complete["session_handle"] = json!("00000000-0000-4000-8000-000000000000");
    sandbox.request("session.settle", complete.clone(), Some("invalid_input"));
    complete["session_handle"] = handle.clone();
    assert_eq!(
        sandbox.ok("session.settle", complete)[0]["outcome"],
        "simulated"
    );
    assert!(
        sandbox
            .peek(Value::Null, "main", "301")
            .iter()
            .all(|row| row["sequence_number"] != "307")
    );
    assert_eq!(
        sandbox.ok("session.release", lease)[0]["outcome"],
        "released_locally"
    );
    sandbox.finish(0);

    let mut reset = Sandbox::open("session-work", &[]);
    assert_eq!(reset.peek(Value::Null, "main", "301"), before);
    let reset_lease = reset.ok("session.accept", approve);
    reset.request("session.state_read", read, Some("invalid_input"));
    let reset_state = reset.ok(
        "session.state_read",
        json!({
            "session_handle": reset_lease[0]["session_handle"], "include_payload": true,
        }),
    );
    assert_eq!(reset_state[0]["payload"]["data"], seeded);
    reset.close();

    let mut expired = Sandbox::open("session-work", &["--lifetime-ms", "2500"]);
    let expiring = expired.ok(
        "session.accept",
        json!({"limit": 1, "approval": {"apply": true}}),
    );
    let held = expired.ok(
        "session.receive",
        json!({"session_handle": expiring[0]["session_handle"], "limit": 1, "approval": {"apply": true}}),
    );
    assert_eq!(held[0]["sequence_number"], "301");
    expired.reply("session.close", None, Some("timeout"));
    expired.finish(5);
}
