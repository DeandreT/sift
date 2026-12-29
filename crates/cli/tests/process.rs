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
    let mut cmd = command(config_dir);
    if matches!(args.first(), Some(&"demo" | &"capabilities")) {
        cmd.env("PATH", config_dir)
            .env("AZURE_CONFIG_DIR", config_dir)
            .env_remove("SSH_AUTH_SOCK");
    }
    let mut child = cmd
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
fn saved_investigations_round_trip_offline_and_refuse_stale_sources() {
    use sift_backend::investigation::saved::{Criteria, Definition};
    use sift_backend::investigation::search::Mode;
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    let profile = format!("{PROFILE}\nendpoint = \"sb://sample.servicebus.windows.net/\"\n");
    std::fs::write(&config, &profile).unwrap();
    let id = dir.path().join("id.json");
    std::fs::write(&id, r#"{"type":"string","value":"private-query"}"#).unwrap();
    let target = format!("{ID}@sample.servicebus.windows.net/queue/input");
    let main = format!("main:{target}");
    let sub = format!("{ID}@sample.servicebus.windows.net/sub/events/audit");
    let dlq = format!("dlq:{sub}");
    let file = dir.path().join("trace.json");
    let path = file.to_str().unwrap();
    let save = [
        "namespace",
        "trace",
        "--source",
        &main,
        "--source",
        &dlq,
        "--id-file",
        id.to_str().unwrap(),
        "--save-as",
        path,
        "--name",
        "Audit",
        "--selected-only",
        "--limit",
        "17",
    ];
    assert!(run(dir.path(), &save).status.success());
    assert!(!run(dir.path(), &save).status.success());
    let plan = Definition::load(&file).unwrap();
    assert!(plan.selected_only && plan.criteria.needs_input());
    assert_eq!(plan.limits.total, 17);
    assert_eq!(plan.sources.len(), 2);
    assert!(
        !std::fs::read_to_string(&file)
            .unwrap()
            .contains("private-query")
    );
    let open = ["namespace", "reopen", "--file", path];
    let mut with_id = open.to_vec();
    with_id.extend(["--id-file", id.to_str().unwrap()]);
    let preview = run(dir.path(), &with_id);
    assert!(preview.status.success());
    assert!(!String::from_utf8_lossy(&preview.stdout).contains("private-query"));
    let parsed: Value = serde_json::from_slice(&preview.stdout).unwrap();
    assert_eq!(parsed["items"][0]["offline"], true);
    assert_eq!(parsed["items"][0]["needs_input"], false);
    let second = dir.path().join("full.json");
    let mut full = save.to_vec();
    full[9] = second.to_str().unwrap();
    full.extend(["--include-values", "--source-filter", "audit"]);
    assert!(run(dir.path(), &full).status.success());
    let plan = Definition::load(&second).unwrap();
    assert_eq!(plan.source_filter, "audit");
    assert!(matches!(
        plan.criteria,
        Criteria::Search {
            mode: Mode::Trace,
            id: Some(_),
            ..
        }
    ));
    check_saved_groups(&dir, &target, &sub);
    check_desktop_trace_handoff();
    for changed in [
        profile.replace("sample.", "changed."),
        profile.replace("staging", "prod"),
        String::new(),
    ] {
        std::fs::write(&config, changed).unwrap();
        assert!(!run(dir.path(), &open).status.success());
    }
}

// The desktop frame test consumes this exact file, including the binding bytes.
fn check_desktop_trace_handoff() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    let profile = r#"schema_version = 1
[[profiles]]
id = "00000000-0000-0000-0000-000000000001"
name = "East"
endpoint = "sb://sample.servicebus.windows.net/"
auto_connect = false
auth = { kind = "connection_string" }
"#;
    std::fs::write(&config, profile).unwrap();
    let key = dir.path().join("key.json");
    let order: Value = serde_json::from_str(include_str!("support/order-flow.json")).unwrap();
    std::fs::write(&key, order["message"].to_string()).unwrap();
    let found = run(
        dir.path(),
        &[
            "namespace",
            "find",
            "--source",
            "main:00000000-0000-0000-0000-000000000001@sample.servicebus.windows.net/queue/orders",
            "--id-file",
            key.to_str().unwrap(),
        ],
    );
    assert!(found.status.success());
    let result: Value = serde_json::from_slice(&found.stdout).unwrap();
    assert_eq!(result["items"][0]["mode"], "message");
    assert!(!result.to_string().contains("order-22"));
    std::fs::write(&key, order["correlation"].to_string()).unwrap();
    let file = dir.path().join("desktop.json");
    let path = file.to_str().unwrap();
    let saved = run(
        dir.path(),
        &[
            "namespace",
            "trace",
            "--source",
            "main:00000000-0000-0000-0000-000000000001@sample.servicebus.windows.net/queue/orders",
            "--source",
            "dlq:00000000-0000-0000-0000-000000000001@sample.servicebus.windows.net/queue/orders",
            "--id-file",
            key.to_str().unwrap(),
            "--save-as",
            path,
            "--name",
            "Order trail",
            "--include-values",
            "--source-filter",
            "orders",
            "--selected-only",
            "--per-source",
            "9",
            "--limit",
            "17",
            "--source-bytes",
            "524289",
            "--max-bytes",
            "1048579",
            "--source-ms",
            "1234",
            "--timeout-ms",
            "4321",
        ],
    );
    assert!(saved.status.success());
    let emitted: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    let fixture: Value =
        serde_json::from_str(include_str!("support/desktop-trace-v1.json")).unwrap();
    assert_eq!(emitted, fixture);
    inspect_reopened_order(dir.path(), path, &order);
    std::fs::write(&config, profile.replace("sample.", "rebound.")).unwrap();
    let stale = run(dir.path(), &["namespace", "reopen", "--file", path]);
    assert_eq!(stale.status.code(), Some(4));
    let response: Value = serde_json::from_slice(&stale.stdout).unwrap();
    assert_eq!(response["items"][0]["offline"], true);
    assert_eq!(
        response["items"][0]["sources"][0]["problem"],
        "Namespace host changed or missing"
    );
}

fn inspect_reopened_order(dir: &Path, path: &str, order: &Value) {
    let review = run(
        dir,
        &["namespace", "reopen", "--file", path, "--show-values"],
    );
    assert!(review.status.success());
    let response: Value = serde_json::from_slice(&review.stdout).unwrap();
    let plan = &response["items"][0];
    assert_eq!(plan["offline"], true);
    assert_eq!(plan["criteria"]["id"], order["correlation"]);
    assert!(plan.get("handle").is_none());
    // Payload inspection uses a separate export, never content from a search hit.
    let original = order["main"]["body"].as_str().unwrap().as_bytes();
    let source = dir.join("main.bin");
    std::fs::write(&source, original).unwrap();
    let output = run(
        dir,
        &[
            "payload",
            "inspect",
            source.to_str().unwrap(),
            "--layers",
            "base64",
        ],
    );
    assert!(output.status.success());
    let body: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(body["items"][0]["text"], order["dlq"]["body"]);
    assert_eq!(std::fs::read(&source).unwrap(), original);
}

fn check_saved_groups(dir: &tempfile::TempDir, target: &str, sub: &str) {
    use sift_backend::investigation::saved::Definition;
    let groups = dir.path().join("groups.json");
    assert!(
        run(
            dir.path(),
            &[
                "namespace",
                "investigate",
                "--source",
                target,
                "--source",
                sub,
                "--property",
                "region",
                "--include-values",
                "--name",
                "Groups",
                "--save-as",
                groups.to_str().unwrap()
            ]
        )
        .status
        .success()
    );
    let grouped = Definition::load(&groups).unwrap();
    assert_eq!(grouped.limits.property.as_deref(), Some("region"));
    assert!(
        grouped
            .sources
            .iter()
            .all(|p| p.target.source.is_dead_letter())
    );
}

#[test]
fn search_and_trace_preview_private_ids_and_report_missing_sources() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("id.json");
    std::fs::write(&file, r#"{"type":"string","value":"private-query"}"#).unwrap();
    let queue = format!("main:{ID}@sample.servicebus.windows.net/queue/input");
    let sub = format!("dlq:{ID}@sample.servicebus.windows.net/sub/events/audit");
    for verb in ["find", "trace"] {
        let mut args = vec![
            "namespace",
            verb,
            "--source",
            &queue,
            "--source",
            &sub,
            "--id-file",
            file.to_str().unwrap(),
        ];
        let preview = run(dir.path(), &args);
        assert!(preview.status.success());
        let result: Value = serde_json::from_slice(&preview.stdout).unwrap();
        assert_eq!(
            result["items"][0]["preview"][0]["source"]["sub_queue"],
            "Main"
        );
        assert_eq!(
            result["items"][0]["preview"][1]["source"]["sub_queue"],
            "DeadLetter"
        );
        args.extend(["--scan", "--output", "jsonl"]);
        let scan = run(dir.path(), &args);
        assert_eq!(scan.status.code(), Some(4));
        let lines = jsonl(&scan);
        let report = &lines[lines.len() - 2]["item"]["report"];
        assert_eq!(report["sources"][1]["coverage"], "unavailable");
        for output in [preview, scan] {
            assert!(!String::from_utf8_lossy(&output.stdout).contains("private-query"));
            assert!(!String::from_utf8_lossy(&output.stderr).contains("private-query"));
        }
    }
}

#[test]
fn investigation_previews_exact_dead_letters_and_reports_missing_profiles_offline() {
    let dir = tempfile::tempdir().unwrap();
    let queue = format!("{ID}@sample.servicebus.windows.net/queue/audit");
    let sub = format!("{ID}@sample.servicebus.windows.net/sub/events/audit");
    let args = [
        "namespace",
        "investigate",
        "--source",
        queue.as_str(),
        "--source",
        sub.as_str(),
    ];
    let preview = run(dir.path(), &args);
    assert!(preview.status.success());
    let json: Value = serde_json::from_slice(&preview.stdout).unwrap();
    assert_eq!(json["command"], "namespace.investigate");
    let targets = &json["items"][0]["preview"];
    assert_eq!(targets[0]["source"]["sub_queue"], "DeadLetter");
    assert_eq!(
        targets[1]["source"]["entity"]["Subscription"]["topic"],
        "events"
    );
    let mut scan = args.to_vec();
    scan.extend(["--scan", "--output", "jsonl"]);
    let result = run(dir.path(), &scan);
    assert_eq!(result.status.code(), Some(4));
    let lines = jsonl(&result);
    let summary = &lines[lines.len() - 2]["item"];
    assert_eq!(summary["inspected"], 0);
    assert_eq!(summary["sources"][0]["coverage"], "unavailable");
    assert_eq!(summary["sources"][1]["coverage"], "unavailable");
    for extra in [
        ["--source", queue.as_str()],
        ["--source", "private-sentinel"],
        ["--limit", "0"],
        ["--out", "private-sentinel"],
    ] {
        let mut invalid = args.to_vec();
        invalid.extend(extra);
        let rejected = run(dir.path(), &invalid);
        assert_eq!(rejected.status.code(), Some(2));
        assert!(!String::from_utf8_lossy(&rejected.stderr).contains("private-sentinel"));
        assert!(!String::from_utf8_lossy(&rejected.stdout).contains("private-sentinel"));
    }
}

#[test]
fn bulk_review_is_offline_and_changed_jobs_cannot_apply() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("config.toml"), PROFILE).unwrap();
    let path = dir.path().join("job.jsonl");
    let receipts = dir.path().join("receipts.jsonl");
    let sample = include_str!("../../../docs/examples/advanced-bulk.jsonl");
    std::fs::write(&path, sample).unwrap();
    let mut args = vec![
        "message",
        "bulk",
        "--profile",
        ID,
        "--manifest",
        path.to_str().unwrap(),
    ];
    let output = run(dir.path(), &args);
    assert!(output.status.success());
    assert!(!String::from_utf8_lossy(&output.stdout).contains("sample order"));
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    let summary = &result["items"][0];
    assert_eq!(summary["groups"][0]["destination"], "queue:orders");
    assert_eq!(summary["groups"][1]["destination"], "topic:sample.events");
    args.extend([
        "--apply",
        "--receipts",
        receipts.to_str().unwrap(),
        "--review",
        summary["review"].as_str().unwrap(),
        "--confirm-destination",
        "orders",
    ]);
    assert_eq!(run(dir.path(), &args).status.code(), Some(2));
    args.extend(["--confirm-destination", "sample.events"]);
    std::fs::write(&path, sample.replace("sample order", "changed")).unwrap();
    assert_eq!(run(dir.path(), &args).status.code(), Some(2));
    assert!(!receipts.exists());
}

#[test]
fn archive_and_preset_have_distinct_offline_command_surfaces() {
    let dir = tempfile::tempdir().unwrap();
    for (verb, expected, excluded) in [
        ("archive", "--resume", "--preset"),
        ("preset", "--preset", "--resume"),
    ] {
        let help = run(dir.path(), &["message", verb, "--help"]);
        assert!(help.status.success());
        let text = std::str::from_utf8(&help.stdout).unwrap();
        assert!(text.contains(expected));
        assert!(!text.contains(excluded));
        let invalid = run(dir.path(), &["message", verb, excluded]);
        assert_eq!(invalid.status.code(), Some(2));
    }
}

#[test]
fn preset_preview_is_offline_and_values_require_opt_in() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("config.toml"), PROFILE).unwrap();
    let payload = dir.path().join("sample.json");
    std::fs::write(&payload, r#"{"header":{"unit":"orchard","class":"rush"}}"#).unwrap();
    let mut args = vec![
        "message",
        "preset",
        "--profile",
        ID,
        "--preset",
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../docs/examples/dispatch.sift-preset.json"
        ),
        "--file",
        payload.to_str().unwrap(),
    ];
    let preview = run(dir.path(), &args);
    assert!(preview.status.success());
    let result: Value = serde_json::from_slice(&preview.stdout).unwrap();
    assert_eq!(result["command"], "message.preset");
    let item = &result["items"][0];
    assert_eq!(item["destination"]["topic"], "dispatch.events");
    assert!(item.get("template").is_none());
    assert!(item.get("fields").is_none());
    args.push("--include-message");
    let detailed = run(dir.path(), &args);
    assert!(detailed.status.success());
    let result: Value = serde_json::from_slice(&detailed.stdout).unwrap();
    let item = &result["items"][0];
    let id = &item["fields"][1]["value"]["value"];
    assert_eq!(id.as_str().unwrap().len(), 26);
    assert_eq!(id, &item["fields"][2]["value"]["value"]);
    assert!(item["template"].is_object());
    args.push("--apply");
    assert!(!run(dir.path(), &args).status.success());
}

#[test]
fn preset_defaults_before_wire_validation_without_the_batch_row_limit() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("config.toml"), PROFILE).unwrap();
    let preset = dir.path().join("preset.json");
    let json = r#"{
        "version":1,"alias":"sample","environment":"staging",
        "profile_id":"00000000-0000-4000-8000-000000000001",
        "destination":{"queue":"events"},"fields":[{"key":"message_id","source":"uuid"}]
    }"#;
    std::fs::write(&preset, json).unwrap();
    let args = [
        "message",
        "preset",
        "--profile",
        ID,
        "--preset",
        preset.to_str().unwrap(),
        "--template",
        "--file",
        "-",
        "--include-message",
    ];
    // Each control character is six JSON bytes but only one byte on the wire.
    let body = "\u{1}".repeat(180 * 1024);
    let draft = json!({
        "format":"sift-message", "version":1, "message_id":"",
        "body":{"encoding":"utf8","data":body}
    });
    let mut bytes = serde_json::to_vec(&draft).unwrap();
    assert!(bytes.len() > 1024 * 1024 && bytes.len() < 4 * 1024 * 1024);
    let output = run_with_input(dir.path(), &args, &bytes);
    assert!(output.status.success());
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    let template = &result["items"][0]["template"];
    let id = template["message_id"].as_str().unwrap();
    assert!(uuid::Uuid::parse_str(id).is_ok());
    assert_eq!(template["body"]["data"], body);
    bytes.resize(4 * 1024 * 1024 + 1, b' ');
    let oversized = run_with_input(dir.path(), &args, &bytes);
    assert!(!oversized.status.success());
}

#[test]
fn offline_preset_rejects_scope_conflicts_invalid_inputs_and_protected_whitespace() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    let preset = dir.path().join("preset.json");
    let template = dir.path().join("draft.json");
    let json = r#"{
        "version":1,"alias":"sample","environment":"staging",
        "profile_id":"00000000-0000-4000-8000-000000000001",
        "destination":{"queue":"events"},"fields":[
            {"key":"subject","source":{"literal":"rush"}}
        ]
    }"#;
    std::fs::write(&preset, json).unwrap();
    std::fs::write(&config, PROFILE).unwrap();
    let preview = || {
        let args = [
            "message",
            "preset",
            "--profile",
            ID,
            "--preset",
            preset.to_str().unwrap(),
            "--file",
            template.to_str().unwrap(),
            "--template",
        ];
        let output = run(dir.path(), &args);
        for bytes in [&output.stdout, &output.stderr] {
            assert!(!String::from_utf8_lossy(bytes).contains("private-sentinel"));
        }
        output.status.success()
    };
    let mut draft = json!({
        "format":"sift-message", "version":1,
        "body":{"encoding":"utf8","data":"private-sentinel"}
    });
    for subject in [" rush ", "   ", "private-sentinel"] {
        draft["subject"] = json!(subject);
        std::fs::write(&template, draft.to_string()).unwrap();
        assert!(!preview());
    }
    draft["subject"] = Value::Null;
    std::fs::write(&template, draft.to_string()).unwrap();
    assert!(preview());
    let scoped = format!("{PROFILE}\nsas_credential_scope = {{ kind = 'queue', name = 'other' }}");
    std::fs::write(&config, scoped).unwrap();
    assert!(!preview());
    std::fs::write(&config, PROFILE).unwrap();
    std::fs::write(&preset, "private-sentinel").unwrap();
    assert!(!preview());
    std::fs::write(&preset, vec![b' '; 65_537]).unwrap();
    assert!(!preview());
    std::fs::write(&preset, json).unwrap();
    std::fs::write(&template, "private-sentinel").unwrap();
    assert!(!preview());
    std::fs::write(&template, vec![b' '; 4 * 1024 * 1024 + 1]).unwrap();
    assert!(!preview());
}

#[test]
fn profile_edits_preserve_v1_preferences_and_never_launch_sign_in() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    std::fs::write(
        &config,
        r#"
schema_version = 1
[ui]
theme = "dark"
dark_theme = "sift-dark"
peek_batch = 37
"#,
    )
    .unwrap();
    let preview = [
        "profile",
        "add",
        "--name",
        "Ops",
        "--auth",
        "azure-cli",
        "--namespace",
        "orders.servicebus.windows.net",
        "--environment",
        "prod",
    ];
    let before = std::fs::read(&config).unwrap();
    assert!(run(dir.path(), &preview).status.success());
    assert_eq!(std::fs::read(&config).unwrap(), before);
    let added = run(dir.path(), &[preview.as_slice(), &["--apply"]].concat());
    assert!(added.status.success(), "{added:?}");
    let duplicate = run(
        dir.path(),
        &[
            "profile",
            "add",
            "--name",
            "ops",
            "--auth",
            "azure-cli",
            "--namespace",
            "other.servicebus.windows.net",
            "--apply",
        ],
    );
    assert_eq!(duplicate.status.code(), Some(4));
    let denied = run(
        dir.path(),
        &[
            "profile",
            "update",
            "--profile",
            "Ops",
            "--name",
            "New",
            "--apply",
        ],
    );
    assert_eq!(denied.status.code(), Some(2));
    let updated = run(
        dir.path(),
        &[
            "profile",
            "update",
            "--profile",
            "Ops",
            "--name",
            "New",
            "--auto-connect",
            "true",
            "--confirm",
            "Ops",
            "--apply",
        ],
    );
    assert!(updated.status.success(), "{updated:?}");
    let found = run(dir.path(), &["profile", "get", "--profile", "new"]);
    let data: Value = serde_json::from_slice(&found.stdout).unwrap();
    assert_eq!(
        data["items"][0]["namespace"],
        "orders.servicebus.windows.net"
    );
    assert_eq!(data["items"][0]["auto_connect"], true);
    let current = sift_core::config::AppConfig::load_from(&config).unwrap();
    assert_eq!(current.ui.theme, sift_core::config::ThemePreference::Dark);
    assert_eq!(current.ui.peek_batch, 37);
    let removed = run(
        dir.path(),
        &[
            "profile",
            "remove",
            "--profile",
            "New",
            "--confirm",
            "New",
            "--apply",
        ],
    );
    assert!(removed.status.success(), "{removed:?}");
    let after_removal = sift_core::config::AppConfig::load_from(&config).unwrap();
    assert_eq!(after_removal.profiles.len(), 0);
}

#[test]
fn management_preview_and_invalid_input_never_open_the_broker() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("config.toml"),
        PROFILE.replace("staging", "prod"),
    )
    .unwrap();
    let command = [
        "entity",
        "update",
        "--profile",
        ID,
        "--queue",
        "orders",
        "--file",
        "-",
    ];
    let preview = run_with_input(dir.path(), &command, br#"{"status":"SendDisabled"}"#);
    assert!(preview.status.success(), "{preview:?}");
    let data: Value = serde_json::from_slice(&preview.stdout).unwrap();
    assert_eq!(data["items"][0]["applied"], false);
    assert_eq!(data["items"][0]["target"]["queue"], "orders");
    for invalid in [
        br#"{"name":"another-queue"}"#.as_slice(),
        br#"{"status":"canary-secret-unsupported-state"}"#,
        br#"{"surprise":true}"#,
    ] {
        let rejected = run_with_input(
            dir.path(),
            &[command.as_slice(), &["--apply"]].concat(),
            invalid,
        );
        assert_eq!(rejected.status.code(), Some(2), "{rejected:?}");
        assert!(!String::from_utf8_lossy(&rejected.stdout).contains("canary-secret"));
        assert!(!String::from_utf8_lossy(&rejected.stderr).contains("canary-secret"));
    }
    let future_export = run_with_input(
        dir.path(),
        &[
            "namespace",
            "import",
            "--profile",
            ID,
            "--file",
            "-",
            "--apply",
        ],
        br#"{"sift_export_version":99}"#,
    );
    assert_eq!(future_export.status.code(), Some(2));
}

#[test]
fn legacy_import_checks_the_whole_input_and_ambiguous_ids_before_vault_access() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    let (_, fields) = PROFILE.split_once("[[profiles]]").unwrap();
    let duplicate = fields.replace("Staging 東京", "Different name");
    let original = format!("{PROFILE}\n[[profiles]]{duplicate}");
    std::fs::write(&config, &original).unwrap();
    let xml = dir.path().join("legacy.config");
    let entry = r#"<serviceBusNamespaces><add key="Staging 東京" value="Endpoint=sb://staging.servicebus.windows.net/;SharedAccessKeyName=stub;SharedAccessKey=never-echo-this"/></serviceBusNamespaces>"#;
    std::fs::write(&xml, entry).unwrap();
    let args = ["profile", "import-legacy", "--file", xml.to_str().unwrap()];
    let preview = run(dir.path(), &args);
    assert!(preview.status.success(), "{preview:?}");
    assert!(!String::from_utf8_lossy(&preview.stdout).contains("never-echo-this"));
    let rejected = run(dir.path(), &[args.as_slice(), &["--apply"]].concat());
    assert_eq!(rejected.status.code(), Some(4), "{rejected:?}");
    assert_eq!(std::fs::read_to_string(&config).unwrap(), original);
    std::fs::write(&xml, format!("{entry}<truncated")).unwrap();
    let rejected = run(dir.path(), &args);
    assert_eq!(rejected.status.code(), Some(2));
    assert!(!String::from_utf8_lossy(&rejected.stderr).contains("never-echo-this"));
}

#[test]
#[cfg(target_os = "linux")]
fn failed_sas_profile_save_never_keeps_a_dangling_config_or_echoes_the_secret() {
    let dir = tempfile::tempdir().unwrap();
    let mut cli = command(dir.path());
    cli.env("DBUS_SESSION_BUS_ADDRESS", "disabled");
    let mut child = cli
        .args([
            "profile",
            "add",
            "--name",
            "Local",
            "--auth",
            "sas",
            "--secret-stdin",
            "--apply",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let secret = b"Endpoint=sb://local.servicebus.windows.net/;SharedAccessKeyName=fixture;SharedAccessKey=canary-secret\n";
    child.stdin.take().unwrap().write_all(secret).unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    assert!(!dir.path().join("config.toml").exists());
    assert!(!String::from_utf8_lossy(&output.stdout).contains("canary-secret"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("canary-secret"));
}

fn view_items(dir: &Path, args: &[&str]) -> Vec<Value> {
    let mut command = vec!["view", args[0], "--profile", ID];
    command.extend_from_slice(&args[1..]);
    let output = run(dir, &command);
    assert!(output.status.success(), "{command:?}: {:?}", output.stderr);
    assert_eq!(output.stderr, b"");
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["command"], format!("view.{}", args[0]));
    result["items"].as_array().unwrap().clone()
}

fn preview_then_apply(dir: &Path, args: &[&str]) -> Value {
    let path = dir.join("config.toml");
    let bytes = std::fs::read(&path).unwrap();
    let preview = &view_items(dir, args)[0];
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    assert_eq!(preview["effect"], "preview");
    assert_eq!(preview["profile_id"], ID);
    let mut applied = args.to_vec();
    applied.push("--apply");
    let receipt = &view_items(dir, &applied)[0];
    assert_eq!(receipt["effect"], "confirmed");
    assert_eq!(receipt["before"], preview["before"]);
    if args[0] == "save" {
        assert!(preview["after"]["id"].is_null());
        assert!(receipt["after"]["id"].is_string());
        assert_eq!(receipt["after"]["settings"], preview["after"]["settings"]);
    } else {
        assert_eq!(receipt["after"], preview["after"]);
    }
    assert_ne!(std::fs::read(path).unwrap(), bytes);
    receipt.clone()
}

fn reset_layout(dir: &Path, id: &str) -> Value {
    use sift_core::config::{MessageColumn, MessageTableSettings, TriageView};

    let reset = preview_then_apply(
        dir,
        &[
            "update",
            "--view",
            id,
            "--clear-sort",
            "--search-all-columns",
            "--default-columns",
        ],
    );
    let read = || {
        let record = view_items(dir, &["apply", "--view", id]).remove(0);
        serde_json::from_value::<TriageView>(record).unwrap()
    };
    let defaults = read();
    assert_eq!(json!(defaults), reset["after"]);
    assert_eq!(defaults.id.to_string(), id);
    assert_eq!(defaults.settings.peek_count, 12);
    let table = &defaults.settings.table;
    assert_eq!(table.query, "prop:tenant=acme");
    assert!(table.search_body);
    assert_eq!(table.scope, None);
    assert_eq!(table.sort, None);
    assert!(table.same_columns(&MessageTableSettings::default()));

    let all = preview_then_apply(dir, &["update", "--view", id, "--show-all-columns"]);
    let shown = read();
    assert_eq!(shown.id, defaults.id);
    assert_eq!(shown.settings.table.query, table.query);
    assert!(
        MessageColumn::ALL
            .into_iter()
            .all(|col| shown.settings.table.is_column_visible(col))
    );
    assert_eq!(json!(shown), all["after"]);
    all["after"].clone()
}

#[test]
fn saved_triage_view_round_trips_without_opening_the_vault() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let path = dir.join("config.toml");
    std::fs::write(&path, format!("# preserve preview bytes\n{PROFILE}")).unwrap();
    let other = preview_then_apply(dir, &["save", "--name", "Other", "--limit", "3"]);
    let baseline = sift_core::config::AppConfig::load_from(&path).unwrap();
    let saved = preview_then_apply(
        dir,
        &[
            "save",
            "--name",
            "Alerts",
            "--limit",
            "9",
            "--filter",
            "prop:tenant=acme",
            "--search-column",
            "message-id",
            "--search-body",
            "--sort",
            "subject",
            "--descending",
            "--columns",
            "message-id,subject",
        ],
    );
    let view = &saved["after"];
    assert_eq!(view["settings"]["table"]["query"], "prop:tenant=acme");
    assert_eq!(view["settings"]["table"]["scope"], "message_id");
    assert_ne!(
        view["settings"]["table"]["hidden"].as_array().unwrap(),
        &Vec::<Value>::new()
    );
    assert_eq!(view["settings"]["table"]["sort"]["direction"], "descending");
    assert_eq!(view["settings"]["peek_count"], 9);
    let id = view["id"].as_str().unwrap();
    let updated = preview_then_apply(
        dir,
        &["update", "--view", id, "--limit", "12", "--sort", "subject"],
    );
    assert_eq!(updated["before"], *view);
    assert_eq!(updated["after"]["settings"]["peek_count"], 12);
    assert_eq!(
        updated["after"]["settings"]["table"],
        view["settings"]["table"]
    );
    let reset = reset_layout(dir, id);
    let renamed = preview_then_apply(dir, &["rename", "--view", "alerts", "--name", "Urgent"]);
    assert_eq!(renamed["before"], reset);
    assert_eq!(renamed["after"]["name"], "Urgent");
    assert_eq!(renamed["after"]["id"], id);
    let bytes = std::fs::read(&path).unwrap();
    assert_eq!(
        view_items(dir, &["apply", "--view", "urgent"]),
        [renamed["after"].clone()]
    );
    assert_eq!(
        view_items(dir, &["list"]),
        [other["after"].clone(), renamed["after"].clone()]
    );
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    reject_conflicting_edits(dir, id);
    let removed = preview_then_apply(dir, &["remove", "--view", id]);
    assert_eq!(removed["before"], renamed["after"]);
    assert_eq!(removed["after"], Value::Null);
    assert!(baseline.profiles[0].auto_connect);
    assert_eq!(
        sift_core::config::AppConfig::load_from(&path).unwrap(),
        baseline
    );
}

fn reject_conflicting_edits(dir: &Path, id: &str) {
    let path = dir.join("config.toml");
    let bytes = std::fs::read(&path).unwrap();
    for args in [
        &["save", "--name", "urgent", "--limit", "2"][..],
        &["update", "--view", id, "--limit", "0"],
        &["update", "--view", id, "--clear-sort", "--sort", "subject"],
        &["update", "--view", id, "--clear-sort", "--descending"],
        &[
            "update",
            "--view",
            id,
            "--search-all-columns",
            "--search-column",
            "subject",
        ],
        &[
            "update",
            "--view",
            id,
            "--show-all-columns",
            "--default-columns",
        ],
        &[
            "update",
            "--view",
            id,
            "--default-columns",
            "--columns",
            "subject",
        ],
        &[
            "update",
            "--view",
            id,
            "--show-all-columns",
            "--columns",
            "subject",
        ],
        &["rename", "--view", id, "--name", "other"],
        &["remove", "--view", "missing"],
    ] {
        let mut command = vec!["view", args[0], "--profile", ID];
        command.extend_from_slice(&args[1..]);
        for _ in 0..2 {
            assert!(!run(dir, &command).status.success());
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
            command.push("--apply");
        }
    }
}

const DEMO_POISON: &str = "sandbox-config-canary is not TOML !";

fn poison_demo_config(dir: &Path) -> std::path::PathBuf {
    let config = dir.join("config.toml");
    std::fs::write(&config, DEMO_POISON).unwrap();
    config
}

#[test]
fn demo_discovery_is_additive_and_offline() {
    let dir = tempfile::tempdir().unwrap();
    let config = poison_demo_config(dir.path());
    let output = run(dir.path(), &["capabilities", "--output", "json"]);
    assert!(output.status.success());
    assert_eq!(output.stderr, b"");
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    let item = &result["items"][0];
    assert_eq!(result["schema_version"], 1);
    assert_guarded_inventory(&result);
    assert_eq!(item["demo"]["stdio"], "demo.stdio");
    assert_eq!(item["demo"]["snapshot_command"], "demo.message.peek");
    assert_eq!(item["demo"]["offline"], true);
    assert_eq!(item["demo"]["max_events"], 250);
    assert_eq!(item["demo"]["reset"], "--events 0");
    assert_eq!(std::fs::read_to_string(&config).unwrap(), DEMO_POISON);
}

#[test]
fn demo_pages_and_explicit_events_reproduce_without_a_profile() {
    use base64::{Engine as _, engine::general_purpose::STANDARD};

    let dir = tempfile::tempdir().unwrap();
    let config = poison_demo_config(dir.path());
    let help = run(dir.path(), &["demo", "--help"]);
    assert!(help.status.success());
    assert!(String::from_utf8(help.stdout).unwrap().contains("--events"));

    let seeded = run(dir.path(), &["demo", "entity", "get", "--queue", "orders"]);
    let seeded_item: Value = serde_json::from_slice(&seeded.stdout).unwrap();
    assert!(seeded.status.success());
    assert_eq!(seeded.stderr, b"");
    assert_eq!(seeded_item["command"], "demo.entity.get");
    assert_eq!(seeded_item["items"][0]["runtime"]["counts"]["active"], "12");
    assert_eq!(
        seeded_item["items"][0]["runtime"]["counts"]["transfer_dead_letter"],
        "1"
    );
    assert_eq!(
        seeded_item["items"][0]["runtime"]["counts"]["transfer"],
        "0"
    );
    let advanced_args = [
        "demo", "--events", "1", "entity", "get", "--queue", "orders",
    ];
    let advanced = run(dir.path(), &advanced_args);
    let advanced_item: Value = serde_json::from_slice(&advanced.stdout).unwrap();
    assert!(advanced.status.success());
    assert_eq!(
        advanced_item["items"][0]["runtime"]["counts"]["active"],
        "13"
    );
    assert_eq!(advanced.stdout, run(dir.path(), &advanced_args).stdout);
    assert_eq!(
        seeded.stdout,
        run(
            dir.path(),
            &[
                "demo", "--events", "0", "entity", "get", "--queue", "orders"
            ]
        )
        .stdout
    );

    for (source, sequence, expected) in [
        ("main", "2", "msg-000002"),
        ("dead-letter", "702", "msg-000702"),
        ("transfer-dead-letter", "801", "msg-000801"),
    ] {
        let output = run(
            dir.path(),
            &[
                "demo",
                "message",
                "peek",
                "--queue",
                "orders",
                "--source",
                source,
                "--from-sequence",
                sequence,
                "--limit",
                "1",
                "--include-payload",
                "--output",
                "jsonl",
            ],
        );
        assert!(output.status.success());
        assert_eq!(output.stderr, b"");
        let rows = jsonl(&output);
        let item = &rows[0]["item"];
        assert_eq!(item["source"], source);
        assert_eq!(item["sequence_number"], sequence);
        assert_eq!(
            item["typed_message_id"],
            json!({"type": "string", "value": expected})
        );
        let bytes = STANDARD
            .decode(item["payload"]["data"].as_str().unwrap())
            .unwrap();
        let payload: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(payload["destination"], "orders");
        assert_eq!(rows[1]["type"], "status");
        assert_eq!(rows[1]["count"], 1);
    }
    assert_eq!(std::fs::read_to_string(&config).unwrap(), DEMO_POISON);
}

#[test]
fn demo_rejects_profiles_and_large_steps_and_distinguishes_empty_from_missing() {
    let dir = tempfile::tempdir().unwrap();
    let config = poison_demo_config(dir.path());
    for args in [
        vec!["demo", "--events", "251", "entity", "list"],
        vec!["demo", "entity", "list", "--profile", "must-not-resolve"],
        vec!["demo", "message", "receive", "--queue", "orders"],
    ] {
        let output = run(dir.path(), &args);
        assert_eq!(output.status.code(), Some(2));
        assert_eq!(output.stdout, b"");
        assert_eq!(
            std::str::from_utf8(&output.stderr).unwrap().trim(),
            "sift-cli: invalid arguments; use --help."
        );
    }
    for (queue, success) in [("payment-capture", true), ("unknown", false)] {
        let output = run(
            dir.path(),
            &[
                "demo",
                "message",
                "peek",
                "--queue",
                queue,
                "--source",
                "dead-letter",
                "--limit",
                "1",
                "--output",
                "jsonl",
            ],
        );
        let rows = jsonl(&output);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["count"], 0);
        assert_eq!(output.status.success(), success);
        if success {
            assert_eq!(rows[0]["status"], "ok");
        } else {
            assert_eq!(output.status.code(), Some(4));
            assert_eq!(rows[0]["error"]["kind"], "not_found");
        }
    }
    assert_eq!(std::fs::read_to_string(&config).unwrap(), DEMO_POISON);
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
    assert_guarded_inventory(&result);
    assert_eq!(result["items"][0]["max_peek_limit"], 250);
}

fn assert_guarded_inventory(result: &Value) {
    assert_eq!(result["items"][0]["access"], "guarded_writes");
    assert_eq!(
        result["items"][0]["write_commands"],
        json!([
            "message.send",
            "message.batch",
            "message.replay",
            "profile.add",
            "profile.update",
            "profile.remove",
            "profile.import-legacy",
            "entity.create",
            "entity.update",
            "entity.delete",
            "namespace.import",
            "message.schedule",
            "message.cancel-scheduled",
            "message.receive",
            "message.purge",
            "message.resubmit-all",
            "message.resend",
            "rule.create",
            "rule.edit",
            "rule.delete",
            "view.save",
            "view.update",
            "view.rename",
            "view.remove",
            "settings.set",
            "settings.import",
            "settings.export",
            "settings.reset",
            "message.receive_and_settle",
            "message.bulk"
        ])
    );
    assert_eq!(
        result["items"][0]["local_apply_commands"],
        json!([
            "profile.add",
            "profile.update",
            "profile.remove",
            "profile.import-legacy",
            "view.save",
            "view.update",
            "view.rename",
            "view.remove",
            "settings.set",
            "settings.import",
            "settings.export",
            "settings.reset"
        ])
    );
    assert_eq!(result["items"][0]["apply_flag"], "--apply");
    assert_eq!(result["items"][0]["exit_codes"]["partial_or_unknown"], 6);
    let commands = result["items"][0]["commands"].as_array().unwrap();
    let reads = [
        "capabilities",
        "profile.list",
        "profile.get",
        "profile.check",
        "entity.list",
        "entity.get",
        "message.peek",
        "message.validate",
        "message.preset",
        "namespace.export",
        "namespace.summary",
        "message.export",
        "message.archive",
        "namespace.investigate",
        "namespace.find",
        "namespace.trace",
        "namespace.reopen",
        "view.list",
        "view.apply",
        "rule.list",
        "rule.show",
        "rule.preview",
        "payload.inspect",
        "payload.find",
        "payload.diff",
        "payload.export",
        "settings.get",
        "diagnostics",
        "demo.entity.list",
        "demo.entity.get",
        "demo.message.peek",
        "session.stdio",
        "demo.stdio",
    ];
    assert_stdio_inventory(result);
    let writes = result["items"][0]["write_commands"].as_array().unwrap();
    assert_eq!(commands.len(), reads.len() + writes.len());
    for name in reads
        .into_iter()
        .chain(writes.iter().map(|v| v.as_str().unwrap()))
    {
        assert_eq!(commands.iter().filter(|entry| *entry == name).count(), 1);
    }
}

fn assert_stdio_inventory(result: &Value) {
    assert_eq!(result["items"][0]["stdio_apply_field"], "approval.apply");
    assert_eq!(
        result["items"][0]["stdio_commands"],
        json!([
            "message.receive",
            "message.receive_deferred",
            "message.renew",
            "message.settle",
            "message.replay",
            "session.accept",
            "session.receive",
            "session.receive_deferred",
            "session.renew",
            "session.settle",
            "session.release",
            "session.state_read",
            "session.state_set",
            "session.state_clear",
            "session.close"
        ])
    );
}

#[test]
fn rule_preview_uses_typed_metadata_and_works_with_an_unreadable_profile_config() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("config.toml"), "invalid TOML").unwrap();
    let definition = dir.path().join("filter.json");
    let sample = br#"{"format":"sift-message","version":3,"body":{"encoding":"utf8","data":"body-canary"},"subject":"order","application_properties":[{"name":"attempt","value":{"type":"int","value":3}}]}"#;
    for (filter, matches) in [
        (
            json!({"Sql": {"expression": "sys.Label = 'order' AND attempt = 3"}}),
            true,
        ),
        (
            json!({"Correlation": {"properties": [["attempt", "3"]], "property_types": {"attempt": "int"}}}),
            true,
        ),
        (
            json!({"Correlation": {"properties": [["attempt", "3"]]}}),
            false,
        ),
    ] {
        std::fs::write(
            &definition,
            json!({"filter": filter, "action": "SET seen = 1"}).to_string(),
        )
        .unwrap();
        let output = run_with_input(
            dir.path(),
            &[
                "rule",
                "preview",
                "--definition",
                definition.to_str().unwrap(),
                "--sample",
                "-",
                "--output",
                "jsonl",
            ],
            sample,
        );
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.stderr, b"");
        assert!(!String::from_utf8_lossy(&output.stdout).contains("body-canary"));
        let records = jsonl(&output);
        assert_eq!(records[0]["item"]["matches"], matches);
        assert_eq!(records[0]["item"]["action_ignored"], true);
        assert_ne!(records[0]["item"]["explanation"].as_str().unwrap(), "");
        assert_eq!(
            records[1],
            json!({
                "schema_version": 1, "command": "rule.preview", "type": "status",
                "status": "ok", "count": 1
            })
        );
    }
}

#[test]
fn rule_write_preflights_refuse_before_loading_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let address = [
        "--profile",
        "missing",
        "--topic",
        "events",
        "--subscription",
        "audit",
        "--rule",
        "routing",
        "--output",
        "jsonl",
    ];
    let mut delete = vec!["rule", "delete"];
    delete.extend(address);
    let result = run(dir.path(), &delete);
    assert_eq!(result.status.code(), Some(2));
    let records = jsonl(&result);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["command"], "rule.delete");
    assert_eq!(
        records[0]["error"]["message"],
        "A rule write requires --apply."
    );

    let mut create = vec!["rule", "create", "--apply", "--definition", "-"];
    create.extend(address);
    let result = run_with_input(
        dir.path(),
        &create,
        br#"{"filter":{"Correlation":{"properties":[["attempt","redact-this-canary"]],"property_types":{"attempt":"int"}}}}"#,
    );
    assert_eq!(result.status.code(), Some(2));
    let records = jsonl(&result);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["type"], "status");
    assert_eq!(records[0]["error"]["kind"], "invalid_input");
    assert!(
        records[0]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Correlation filter")
    );
    assert!(!String::from_utf8_lossy(&result.stdout).contains("redact-this-canary"));
    assert!(!String::from_utf8_lossy(&result.stderr).contains("redact-this-canary"));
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
fn batch_preflight_is_offline_atomic_and_only_includes_message_contents_on_request() {
    const CORRECTED: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../core/src/message_batch/fixtures/preflight.jsonl"
    ));
    fn detailed_args(file: &str) -> [&str; 8] {
        [
            "message",
            "validate",
            "--batch",
            "--include-message",
            "--file",
            file,
            "--output",
            "jsonl",
        ]
    }

    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("config.toml"), "not valid TOML").unwrap();
    let default = [
        "message", "validate", "--batch", "--file", "-", "--output", "jsonl",
    ];
    let invalid = CORRECTED.replacen(
        r#""type":"int","value":3"#,
        r#""type":"int","value":"private-type-error-canary""#,
        1,
    );

    let redacted = run_with_input(dir.path(), &default, invalid.as_bytes());
    assert_eq!(redacted.status.code(), Some(2));
    let status = jsonl(&redacted);
    assert_eq!(status.len(), 1, "an invalid file has no valid rows");
    assert_eq!(status[0]["count"], 0);
    for output in [&redacted.stdout, &redacted.stderr] {
        assert!(!String::from_utf8_lossy(output).contains("private-type-error-canary"));
    }

    let blocked = run_with_input(dir.path(), &detailed_args("-"), invalid.as_bytes());
    assert_eq!(blocked.status.code(), Some(2));
    let report = jsonl(&blocked);
    assert_eq!(report.len(), 2, "one diagnostic and one terminal status");
    let diagnostic = &report[0]["item"]["diagnostic"];
    assert_eq!(diagnostic["location"], json!({"line": 2}));
    assert!(
        diagnostic["message"]
            .as_str()
            .unwrap()
            .contains(r#"Custom property "attempt": Expected Int, found String"#)
    );
    assert_eq!(report[1]["status"], "error");
    assert_eq!(report[1]["error"]["kind"], "invalid_input");

    let summary = run_with_input(dir.path(), &default, CORRECTED.as_bytes());
    assert!(summary.status.success(), "{summary:?}");
    assert_eq!(summary.stderr, b"");
    assert!(!String::from_utf8_lossy(&summary.stdout).contains("AP9MyA=="));
    let summary = jsonl(&summary);
    assert_eq!(summary[5]["item"]["message"]["ttl_ms"], 180_125);
    assert!(summary[5]["item"].get("template").is_none());

    let corrected = dir.path().join("preflight-fixed.jsonl");
    std::fs::write(&corrected, CORRECTED).unwrap();
    let records = run(dir.path(), &detailed_args(corrected.to_str().unwrap()));
    assert!(records.status.success(), "{records:?}");
    assert_eq!(records.stderr, b"");
    let records = jsonl(&records);
    let sixth = &records[5]["item"];
    assert_eq!(sixth["location"], json!({"line": 6}));
    assert_eq!(
        sixth["template"]["body"],
        json!({"encoding": "base64", "data": "AP9MyA=="})
    );
    assert_eq!(
        sixth["template"]["ttl"],
        json!({"secs": 180, "nanos": 125_000_000})
    );
    assert_eq!(
        sixth["template"]["application_properties"],
        json!([
            {"name": "attempt", "value": {"type": "int", "value": 3}},
            {"name": "attempt-text", "value": "3"},
            {"name": "untouched", "value": {"type": "bool", "value": true}},
        ])
    );
    assert_eq!(records[7]["status"], "ok");
    assert_eq!(records[7]["count"], 7);

    let csv = dir.path().join("spreadsheet.CSV");
    std::fs::write(&csv, "source,body\norders,synthetic").unwrap();
    let csv_result = run(dir.path(), &detailed_args(csv.to_str().unwrap()));
    assert_eq!(csv_result.status.code(), Some(2));
    let csv_report = jsonl(&csv_result);
    assert!(
        csv_report[0]["item"]["diagnostic"]["message"]
            .as_str()
            .unwrap()
            .contains("export replayable JSONL")
    );
}

#[test]
fn batch_preflight_and_publish_reject_csv_names_and_bound_diagnostics() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.toml");
    std::fs::write(&config, PROFILE).unwrap();
    let csv = dir.path().join("display-only.CSV");
    std::fs::write(
        &csv,
        br#"{"format":"sift-message","version":1,"body":{"encoding":"utf8","data":"redaction-canary"}}"#,
    )
    .unwrap();
    let csv = csv.to_str().unwrap();
    let preview = run(
        dir.path(),
        &[
            "message",
            "batch",
            "--profile",
            ID,
            "--queue",
            "orders",
            "--file",
            csv,
            "--output",
            "jsonl",
        ],
    );
    assert_eq!(preview.status.code(), Some(2));
    let result = jsonl(&preview);
    assert_eq!(result.len(), 1);
    assert_eq!(result[0]["error"]["kind"], "invalid_input");
    assert_eq!(result[0]["count"], 0);
    assert!(!String::from_utf8_lossy(&preview.stdout).contains("redaction-canary"));

    let bytes = vec![b' '; sift_core::message_batch::MAX_BATCH_FILE_BYTES + 1];
    let oversized = dir.path().join("oversized.jsonl");
    std::fs::write(&oversized, &bytes).unwrap();
    for (path, input) in [("-", bytes.as_slice()), (oversized.to_str().unwrap(), b"")] {
        let output = run_with_input(
            dir.path(),
            &[
                "message",
                "validate",
                "--batch",
                "--include-message",
                "--file",
                path,
                "--output",
                "jsonl",
            ],
            input,
        );
        assert_eq!(output.status.code(), Some(2));
        let report = jsonl(&output);
        assert_eq!(report.len(), 2);
        assert_eq!(
            report[0]["item"]["diagnostic"],
            json!({
                "location": null, "message": "Batch file exceeds 4 MiB.",
            })
        );
        assert_eq!(report[1]["error"]["kind"], "invalid_input");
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
fn stateless_write_previews_and_production_guards_are_offline() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("config.toml"),
        PROFILE.replace("staging", "prod"),
    )
    .unwrap();
    let template = dir.path().join("message.json");
    std::fs::write(
        &template,
        r#"{"format":"sift-message","version":1,"body":{"encoding":"utf8","data":"test"}}"#,
    )
    .unwrap();
    for (operation, flags, guard) in [
        (
            "schedule",
            vec![
                "--at",
                "2099-01-01T00:00:00Z",
                "--file",
                template.to_str().unwrap(),
            ],
            "--confirm-destination",
        ),
        (
            "cancel-scheduled",
            vec!["--sequence", "-9223372036854775807"],
            "--confirm-destination",
        ),
        (
            "resend",
            vec!["--sequence", "9007199254740993", "--to-topic", "archive"],
            "--confirm-destination",
        ),
        (
            "receive",
            vec!["--mode", "receive-and-delete", "--limit", "2"],
            "--confirm-source",
        ),
        (
            "purge",
            vec!["--source", "dead-letter", "--limit", "2"],
            "--confirm-source",
        ),
        ("resubmit-all", vec!["--limit", "2"], "--confirm-source"),
    ] {
        let mut args = vec![
            "message",
            operation,
            "--profile",
            ID,
            "--queue",
            "orders",
            "--output",
            "jsonl",
        ];
        args.extend(flags);
        let output = run(dir.path(), &args);
        assert_eq!(
            output.status.code(),
            Some(0),
            "{operation}: {:?}",
            output.stderr
        );
        let results = jsonl(&output);
        assert_eq!(results[0]["command"], format!("message.{operation}"));
        assert_eq!(results[0]["item"]["effect"], "preview");
        assert_eq!(results[1]["type"], "status");
        args.push("--apply");
        let denied = run(dir.path(), &args);
        assert_eq!(denied.status.code(), Some(3));
        assert!(String::from_utf8_lossy(&denied.stderr).contains(guard));
        if operation == "resubmit-all" {
            args.extend(["--confirm-source", "orders"]);
            let denied = run(dir.path(), &args);
            assert_eq!(denied.status.code(), Some(3));
            assert!(String::from_utf8_lossy(&denied.stderr).contains("--confirm-destination"));
        }
    }
}

#[test]
fn destructive_message_commands_require_an_explicit_bounded_limit() {
    let dir = tempfile::tempdir().unwrap();
    for (verb, extra) in [
        ("receive", &["--mode", "receive-and-delete"][..]),
        ("purge", &[][..]),
        ("resubmit-all", &[][..]),
        (
            "replay",
            &["--to-queue", "repair", "--mode", "move", "--drain"][..],
        ),
    ] {
        let base = [
            "message",
            verb,
            "--profile",
            ID,
            "--queue",
            "orders",
            "--apply",
        ];
        for limit in [&[][..], &["--limit", "0"], &["--limit", "251"]] {
            let output = run(dir.path(), &[base.as_slice(), extra, limit].concat());
            assert_eq!(output.status.code(), Some(2), "{verb} {limit:?}");
            assert_eq!(output.stdout, b"");
        }
    }
}

#[test]
fn stateless_replay_rejects_ambiguous_selection_and_destructive_transfer_scope() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("config.toml"), PROFILE).unwrap();
    let base = [
        "message",
        "replay",
        "--profile",
        ID,
        "--queue",
        "orders",
        "--to-queue",
        "repair",
        "--mode",
        "copy",
        "--limit",
        "2",
    ];
    for flags in [
        &["--sequence", "4", "--sequence", "4"][..],
        &["--sequence", "4", "--sequence", "5", "--sequence", "6"][..],
        &["--reason", " "][..],
        &["--drain"][..],
        &["--reason", "collision", "--sequence", "4"][..],
    ] {
        assert_eq!(
            run(dir.path(), &[base.as_slice(), flags].concat())
                .status
                .code(),
            Some(2)
        );
    }
    let rejected = run(
        dir.path(),
        &[
            "message",
            "purge",
            "--profile",
            ID,
            "--queue",
            "orders",
            "--source",
            "transfer-dead-letter",
            "--limit",
            "1",
        ],
    );
    assert_eq!(rejected.status.code(), Some(2));
    let selected = run(
        dir.path(),
        &[
            base.as_slice(),
            &["--sequence", "9007199254740993", "--output", "jsonl"],
        ]
        .concat(),
    );
    assert_eq!(
        jsonl(&selected)[0]["item"]["sequences"],
        json!(["9007199254740993"])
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

#[cfg(any(target_os = "linux", windows))]
#[path = "support/sovereign_az.rs"]
mod sovereign_az;

#[cfg(any(target_os = "linux", windows))]
#[test]
fn profile_sovereign_cli_checks_saved_tenant_and_authority() {
    let dir = tempfile::tempdir().unwrap();
    let calls = dir.path().join("az-calls");
    sovereign_az::install(dir.path());
    let command = |authority| {
        let mut child = command(dir.path());
        child
            .env_clear()
            .env("SIFT_CONFIG_DIR", dir.path())
            .env("AZURE_CONFIG_DIR", dir.path())
            .env("PATH", dir.path())
            .env("SIFT_TEST_AZ_CALLS", &calls)
            .env("FIXTURE_AUTHORITY", authority)
            .stdin(Stdio::null());
        #[cfg(windows)]
        child
            .env(
                "SYSTEMROOT",
                std::env::var_os("SYSTEMROOT").expect("Windows system root"),
            )
            .env("PATHEXT", ".CMD")
            .env("TEMP", dir.path())
            .env("TMP", dir.path());
        child
    };
    let profile = [
        "profile",
        "add",
        "--name",
        "Gov",
        "--auth",
        "azure-cli",
        "--namespace",
        "fixture.servicebus.usgovcloudapi.net",
        "--cloud",
        "us-government",
        "--tenant",
        "fixture.onmicrosoft.com",
        "--topic",
        "Orders",
        "--subscription",
        "Billing",
        "--apply",
    ];
    let gov = "https://login.microsoftonline.us";
    let ready = command(gov).args(profile).output().unwrap();
    assert!(ready.status.success(), "{ready:?}");
    assert!(!calls.exists(), "saving settings must not run Azure CLI");
    let record: Value = serde_json::from_slice(&ready.stdout).unwrap();
    assert_eq!(record["items"][0]["profile"]["cloud"], "us_government");
    assert_eq!(
        record["items"][0]["profile"]["scope"],
        json!({"kind":"subscription","topic":"Orders","subscription":"Billing"})
    );
    let wrong_entity = command(gov)
        .args(["entity", "get", "--profile", "Gov", "--queue", "POISON"])
        .output()
        .unwrap();
    assert_eq!(wrong_entity.status.code(), Some(3));
    assert!(
        !calls.exists(),
        "wrong address must never use Azure CLI credentials"
    );
    let check = ["profile", "check", "--profile", "Gov"];
    let denied = command("https://login.microsoftonline.com")
        .args(check)
        .output()
        .unwrap();
    assert_eq!(denied.status.code(), Some(3));
    let cloud_check = "cloud show --output json --only-show-errors";
    assert_eq!(std::fs::read_to_string(&calls).unwrap().trim(), cloud_check);

    std::fs::remove_file(&calls).unwrap();
    let output = command(gov).args(check).output().unwrap();
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    for stream in [&output.stdout, &output.stderr] {
        assert!(!String::from_utf8_lossy(stream).contains(sovereign_az::TOKEN_OUTPUT));
    }
    assert_eq!(
        std::fs::read_to_string(calls)
            .unwrap()
            .lines()
            .collect::<Vec<_>>(),
        [
            cloud_check,
            cloud_check,
            "account get-access-token -o json --scope https://servicebus.azure.net/.default --tenant fixture.onmicrosoft.com",
        ]
    );
}
