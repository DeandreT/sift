#![allow(clippy::unwrap_used)] // Test fixtures fail at the assertion site.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use serde_json::{Value, json};

#[path = "support/executable.rs"]
mod executable;

const ID: &str = "00000000-0000-4000-8000-000000000001";
const PROFILE: &str = r#"
schema_version = 1

[[profiles]]
id = "00000000-0000-4000-8000-000000000001"
name = "Staging 東京"
environment = "staging"
auto_connect = true
auth = { kind = "connection_string" }
"#;

fn command(config_dir: &Path) -> Command {
    let mut command = executable::command();
    command
        .env("SIFT_CONFIG_DIR", config_dir)
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .env("XDG_RUNTIME_DIR", config_dir);
    command
}

fn run(config_dir: &Path, args: &[&str]) -> Output {
    // A fast CLI may close the pipe first. Read-only broker commands must
    // ignore this sentinel either way.
    run_with_input(config_dir, args, b"ignored pipe sentinel")
}

fn run_with_input(config_dir: &Path, args: &[&str], input: &[u8]) -> Output {
    let mut child = command(config_dir)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("launch CLI");
    let _ = child.stdin.take().expect("input pipe").write_all(input);
    child.wait_with_output().expect("wait for CLI")
}

fn jsonl(output: &Output) -> Vec<Value> {
    let text = std::str::from_utf8(&output.stdout).expect("UTF-8 result");
    assert!(text.ends_with('\n'));
    text.lines()
        .map(|line| serde_json::from_str(line).expect("one JSON record"))
        .collect()
}

#[test]
fn discovery_ignores_invalid_config_vault_display_and_stdin() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("config.toml"), "not even TOML !").unwrap();
    let help = run(dir.path(), &["--help"]);
    assert!(help.status.success());
    assert_eq!(help.stderr, b"");
    assert!(
        String::from_utf8(help.stdout)
            .unwrap()
            .contains("Usage: sift-cli")
    );
    let version = run(dir.path(), &["--version"]);
    assert!(version.status.success());
    assert_eq!(version.stderr, b"");
    assert_eq!(
        String::from_utf8(version.stdout).unwrap().trim(),
        concat!("sift-cli ", env!("CARGO_PKG_VERSION")),
    );

    let output = run(dir.path(), &["capabilities", "--output", "json"]);
    assert!(output.status.success());
    assert_eq!(output.stderr, b"");
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["schema_version"], 1);
    assert_eq!(result["command"], "capabilities");
    assert_eq!(result["status"], "ok");
    assert_eq!(result["count"], 1);
    assert_eq!(result["items"][0]["access"], "guarded_writes");
    assert_eq!(
        result["items"][0]["write_commands"],
        json!(["message.send", "message.batch", "message.replay"])
    );
    assert_eq!(result["items"][0]["max_peek_limit"], 250);
}

#[test]
fn profiles_are_local_and_jsonl_always_has_a_terminal_record() {
    let dir = tempfile::tempdir().unwrap();
    let empty = run(dir.path(), &["profile", "list", "--output", "jsonl"]);
    assert!(empty.status.success());
    assert_eq!(empty.stderr, b"");
    assert_eq!(
        jsonl(&empty),
        [json!({
            "schema_version": 1, "command": "profile.list", "type": "status", "status": "ok", "count": 0
        })]
    );
    assert!(!dir.path().join("config.toml").exists());
    std::fs::write(dir.path().join("config.toml"), PROFILE).unwrap();
    let one = run(dir.path(), &["profile", "list", "--output", "jsonl"]);
    assert!(one.status.success());
    assert_eq!(one.stderr, b"");
    assert_eq!(
        jsonl(&one),
        [
            json!({
                "schema_version": 1, "command": "profile.list", "type": "item",
                "item": {"id": ID, "name": "Staging 東京", "auth": "connection_string", "environment": "staging"}
            }),
            json!({
                "schema_version": 1, "command": "profile.list", "type": "status", "status": "ok", "count": 1
            }),
        ]
    );
}

#[test]
fn validate_template_accepts_legacy_files_and_typed_binary_stdin_offline() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("config.toml"), "invalid TOML").unwrap();
    let path = dir.path().join("legacy.json");
    for (version, ttl, millis) in [
        (1, r#""ttl_seconds":15"#, 15_000),
        (2, r#""ttl":{"secs":1,"nanos":500000000}"#, 1_500),
    ] {
        std::fs::write(
            &path,
            format!(
                r#"{{"format":"sift-message","version":{version},"body":{{"encoding":"utf8","data":"東京"}},{ttl},"application_properties":[{{"name":"attempt","value":"3"}}]}}"#
            ),
        )
        .unwrap();
        let output = run(
            dir.path(),
            &["message", "validate", "--file", path.to_str().unwrap()],
        );
        assert!(output.status.success());
        assert_eq!(output.stderr, b"");
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["schema_version"], 1);
        assert_eq!(value["command"], "message.validate");
        assert_eq!(value["items"][0]["body_bytes"], 6);
        assert_eq!(value["items"][0]["ttl_ms"], millis);
    }

    let output = run_with_input(
        dir.path(),
        &["message", "validate", "--file", "-", "--output", "jsonl"],
        br#"{"format":"sift-message","version":3,"body":{"encoding":"base64","data":"AP9M"},"ttl":{"secs":0,"nanos":125000000},"application_properties":[{"name":"stamp","value":{"type":"binary","value":"AP8="}},{"name":"attempt","value":{"type":"int","value":3}}]}"#,
    );
    assert!(output.status.success());
    assert_eq!(output.stderr, b"");
    assert_eq!(
        jsonl(&output),
        [
            json!({
                "schema_version": 1, "command": "message.validate", "type": "item",
                "item": {"body_encoding": "base64", "body_bytes": 3, "application_property_count": 2, "ttl_ms": 125}
            }),
            json!({
                "schema_version": 1, "command": "message.validate", "type": "status", "status": "ok", "count": 1
            }),
        ]
    );
}

#[test]
fn invalid_templates_have_a_redacted_terminal_error() {
    let dir = tempfile::tempdir().unwrap();
    for input in [
        br#"{"format":"secret-canary","version":1,"body":{"encoding":"utf8","data":"text"}}"#
            .as_slice(),
        br#"{"format":"sift-message","version":2,"body":{"encoding":"utf8","data":"secret-canary"},"ttl":{"secs":0,"nanos":1}}"#,
    ] {
        let output = run_with_input(
            dir.path(),
            &["message", "validate", "--file", "-", "--output", "jsonl"],
            input,
        );
        assert_eq!(output.status.code(), Some(2));
        let terminal = jsonl(&output);
        assert_eq!(terminal.len(), 1);
        assert_eq!(terminal[0]["type"], "status");
        assert_eq!(terminal[0]["status"], "error");
        assert_eq!(terminal[0]["count"], 0);
        assert_eq!(terminal[0]["error"]["kind"], "invalid_input");
        assert!(!String::from_utf8_lossy(&output.stdout).contains("secret-canary"));
        assert!(!String::from_utf8_lossy(&output.stderr).contains("secret-canary"));
    }
}

#[test]
fn write_previews_and_production_rejections_do_not_load_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let second = r#"
[[profiles]]
id = "00000000-0000-4000-8000-000000000002"
name = "Repair"
environment = "prod"
auth = { kind = "connection_string" }
"#;
    std::fs::write(
        dir.path().join("config.toml"),
        format!(
            "{}{second}",
            PROFILE.replace("environment = \"staging\"", "environment = \"prod\"")
        ),
    )
    .unwrap();
    let send = [
        "message",
        "send",
        "--profile",
        ID,
        "--queue",
        "orders",
        "--file",
        "-",
    ];
    let input =
        br#"{"format":"sift-message","version":1,"body":{"encoding":"utf8","data":"fixture"}}"#;
    let preview = run_with_input(dir.path(), &send, input);
    assert!(preview.status.success());
    assert_eq!(preview.stderr, b"");
    let preview: Value = serde_json::from_slice(&preview.stdout).unwrap();
    let item = &preview["items"][0];
    assert_eq!(item["index"], 1);
    assert_eq!(item["effect"], "preview");
    assert_eq!(item["destination"]["profile_id"], ID);
    assert_eq!(
        item["destination"]["production_confirmation_required"],
        true
    );

    let denied = run_with_input(dir.path(), &[send.as_slice(), &["--apply"]].concat(), input);
    assert_eq!(denied.status.code(), Some(3));
    let receipt: Value = serde_json::from_slice(&denied.stdout).unwrap();
    assert_eq!(receipt["items"][0]["effect"], "not_sent");
    assert!(
        receipt["error"]["message"]
            .as_str()
            .unwrap()
            .contains("--confirm-destination")
    );

    let replay = [
        "message",
        "replay",
        "--profile",
        ID,
        "--queue",
        "orders",
        "--destination-profile",
        "Repair",
        "--to-topic",
        "repairs",
        "--mode",
        "move",
        "--limit",
        "2",
    ];
    let preview = run(dir.path(), &replay);
    assert!(preview.status.success());
    let preview: Value = serde_json::from_slice(&preview.stdout).unwrap();
    let item = &preview["items"][0];
    assert_eq!(item["source_sub_queue"], "dead-letter");
    assert_eq!(item["effect"], "preview");
    assert_eq!(item["limit"], 2);
    assert_eq!(item["source"]["production_confirmation_required"], true);
    assert_eq!(
        item["destination"]["production_confirmation_required"],
        true
    );

    for (arguments, missing) in [
        (
            ["--apply", "--confirm-destination", "repairs"],
            "--confirm-source",
        ),
        (
            ["--apply", "--confirm-source", "orders"],
            "--confirm-destination",
        ),
    ] {
        let output = run(dir.path(), &[replay.as_slice(), &arguments].concat());
        assert_eq!(output.status.code(), Some(3));
        let result: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert!(
            result["error"]["message"]
                .as_str()
                .unwrap()
                .contains(missing)
        );
    }
}

#[test]
fn replay_preview_rejects_a_subscription_written_as_a_queue() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("config.toml"), PROFILE).unwrap();
    let output = run(
        dir.path(),
        &[
            "message",
            "replay",
            "--profile",
            ID,
            "--queue",
            "events/Subscriptions/fulfillment",
            "--to-queue",
            "orders",
            "--mode",
            "copy",
            "--limit",
            "1",
        ],
    );
    assert_eq!(output.status.code(), Some(2));
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["error"]["kind"], "invalid_input");
}

#[test]
fn unsafe_arguments_and_invalid_limits_never_echo_values() {
    let dir = tempfile::tempdir().unwrap();
    for args in [
        vec!["--not-a-sift-option"],
        vec!["--not-a-sift-option=secret-canary"],
        vec![
            "message",
            "peek",
            "--profile",
            "secret-canary",
            "--queue",
            "orders",
            "--limit",
            "251",
        ],
        vec![
            "message",
            "peek",
            "--profile",
            "secret-canary",
            "--queue",
            "orders",
            "--limit",
            "1",
            "--from-sequence",
            "9223372036854775808",
        ],
    ] {
        let output = run(dir.path(), &args);
        assert_eq!(output.status.code(), Some(2));
        assert_eq!(output.stdout, b"");
        assert_eq!(
            std::str::from_utf8(&output.stderr).unwrap().trim(),
            "sift-cli: invalid arguments; use --help."
        );
    }
}

#[test]
fn ambiguous_selection_refuses_before_reading_the_vault() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    for (id, name) in [
        ("00000000-0000-4000-8000-000000000002", "STAGING 東京"),
        (ID, "Different"),
    ] {
        let second = format!(
            "\n[[profiles]]\nid='{id}'\nname='{name}'\nauth={{kind='connection_string'}}\n"
        );
        std::fs::write(&path, format!("{PROFILE}{second}")).unwrap();
        let output = run(
            dir.path(),
            &[
                "entity",
                "list",
                "--profile",
                "Staging 東京",
                "--output",
                "jsonl",
            ],
        );
        assert_eq!(output.status.code(), Some(2));
        assert_eq!(
            jsonl(&output),
            [json!({
                "schema_version": 1, "command": "entity.list", "type": "status", "status": "error",
                "count": 0, "error": {"kind": "invalid_input", "message": "The saved profile selector is ambiguous."}
            })]
        );
        assert!(
            !String::from_utf8(output.stderr)
                .unwrap()
                .contains("Staging 東京")
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn saved_sas_without_a_session_has_a_terminal_authorization_error() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("config.toml"), PROFILE).unwrap();
    let output = run(
        dir.path(),
        &[
            "message",
            "peek",
            "--profile",
            ID,
            "--queue",
            "orders",
            "--source",
            "dead-letter",
            "--limit",
            "10",
            "--output",
            "jsonl",
        ],
    );
    assert_eq!(output.status.code(), Some(3));
    let rows = jsonl(&output);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["type"], "status");
    assert_eq!(rows[0]["status"], "error");
    assert_eq!(rows[0]["error"]["kind"], "authorization");
}

#[cfg(target_os = "linux")]
#[test]
fn entra_token_failure_never_starts_sign_in_or_echoes_tool_output() {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("config.toml"),
        r#"
schema_version = 1
[[profiles]]
id = "00000000-0000-4000-8000-000000000001"
name = "entra"
endpoint = "sb://sift-cli-fixture.servicebus.windows.net/"
auth = { kind = "azure_ad" }
"#,
    )
    .unwrap();
    let az = dir.path().join("az");
    let calls = dir.path().join("az-calls");
    std::fs::write(
        &az,
        r#"#!/bin/sh
printf '%s\n' "$*" >> "$SIFT_TEST_AZ_CALLS"
if [ "$*" = 'cloud show --output json --only-show-errors' ]; then
    printf '%s\n' '{"name":"AzureCloud","endpoints":{"activeDirectory":"https://login.microsoftonline.com/"}}'
    exit 0
fi
printf 'tool-secret-canary\n' >&2
exit 1
"#,
    )
    .unwrap();
    std::fs::set_permissions(az, std::fs::Permissions::from_mode(0o700)).unwrap();
    let output = command(dir.path())
        .args(["entity", "list", "--profile", "entra"])
        .env("PATH", dir.path())
        .env("SIFT_TEST_AZ_CALLS", &calls)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3));
    let record: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(record["error"]["kind"], "authorization");
    assert!(!String::from_utf8_lossy(&output.stdout).contains("tool-secret-canary"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("tool-secret-canary"));
    let calls = std::fs::read_to_string(calls).unwrap();
    let invocations: Vec<_> = calls.lines().collect();
    let (token, preflight) = invocations.split_last().unwrap();
    let expected_preflight = "cloud show --output json --only-show-errors";
    assert_eq!(preflight.first().copied(), Some(expected_preflight));
    assert!(
        preflight.iter().all(|args| *args == expected_preflight),
        "{calls}"
    );
    assert!(token.starts_with("account get-access-token "), "{calls}");
}
