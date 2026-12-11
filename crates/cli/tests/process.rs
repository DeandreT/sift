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
    let mut child = command(config_dir)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("launch CLI");
    // A fast CLI may close the pipe before the parent writes. Either way the
    // sentinel is not part of the command and must not appear in its results.
    let _ = child
        .stdin
        .take()
        .expect("input pipe")
        .write_all(b"ignored pipe sentinel");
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
    assert_eq!(result["items"][0]["access"], "read_only");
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
