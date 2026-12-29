use std::fs::{self, File};
use std::io::{self, Read as _, Seek as _, SeekFrom, Write as _};
use std::path::Path;
use std::process::{Command, Output, Stdio};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use sift_core::message_file::MessageFile;

#[path = "support/executable.rs"]
mod executable;

fn fixture_command(directory: &Path, args: &[&str]) -> Command {
    let config = directory.join("inaccessible-config");
    fs::write(&config, "this is not a config directory").expect("poison profile storage");
    let mut command = executable::command();
    command
        .current_dir(directory)
        .args(args)
        .env("SIFT_CONFIG_DIR", config)
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            "unix:path=/sift-payload-test-vault-must-not-exist",
        );
    command
}

fn invoke(directory: &Path, args: &[&str], stdin: Option<&[u8]>) -> Output {
    let mut command = fixture_command(directory, args);
    command
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().expect("launch sift-cli");
    if let Some(stdin) = stdin {
        child
            .stdin
            .take()
            .expect("input pipe")
            .write_all(stdin)
            .expect("write fixture");
    }
    child.wait_with_output().expect("wait for process")
}

#[test]
fn payload_compares_exact_decoded_gzip_and_preserves_the_container_on_export() {
    const LIMIT: u64 = 64 * 1024 * 1024;
    let temporary = tempfile::tempdir().expect("test directory");
    let dir = temporary.path();
    for (name, tail) in [("before.gz", b'a'), ("after.gz", b'b')] {
        let file = File::create(dir.join(name)).expect("gzip fixture file");
        let mut gzip = flate2::write::GzEncoder::new(file, flate2::Compression::none());
        io::copy(&mut io::repeat(b'a').take(LIMIT - 1), &mut gzip).expect("stored gzip text");
        gzip.write_all(&[tail]).expect("last byte");
        let stored = gzip.finish().expect("gzip trailer");
        assert!(stored.metadata().expect("stored size").len() > LIMIT);
    }
    let template_path = dir.join("after.sift-message.json");
    let mut template = File::create(&template_path).expect("template file");
    template
        .write_all(br#"{"format":"sift-message","version":1,"body":{"encoding":"base64","data":""#)
        .expect("template prefix");
    let mut base64 = base64::write::EncoderWriter::new(&mut template, &STANDARD);
    io::copy(
        &mut File::open(dir.join("after.gz")).expect("stored gzip"),
        &mut base64,
    )
    .expect("encode exact gzip bytes");
    base64.finish().expect("complete the base64 stream");
    drop(base64);
    template.write_all(b"\"}}").expect("template suffix");
    drop(template);

    for (stdin, format_args) in [
        (template_path, &["--after-format", "template"][..]),
        (dir.join("after.gz"), &[][..]),
    ] {
        let comparison = fixture_command(dir, &["payload", "diff", "before.gz", "-"])
            .args(format_args)
            .stdin(File::open(&stdin).expect("open as stdin"))
            .output()
            .expect("run sift-cli");
        assert!(
            comparison.status.success(),
            "{stdin:?}: {}",
            String::from_utf8_lossy(&comparison.stderr)
        );
        assert!(comparison.stdout.len() < 1024, "{stdin:?}");
        let record: Value = serde_json::from_slice(&comparison.stdout).expect("versioned JSON");
        assert_eq!(record["schema_version"], 1);
        let payload = &record["items"][0]["payload"];
        assert_eq!(payload["status"], "partial", "{stdin:?}");
        assert_eq!(payload["first_difference_byte"], LIMIT, "{stdin:?}");
        assert_eq!(
            payload["lines"].as_array().expect("bounded context").len(),
            2
        );
    }

    let saved = ok(
        dir,
        &[
            "payload",
            "export",
            "after.sift-message.json",
            "--input-format",
            "template",
            "--destination",
            "exported.gz",
        ],
        None,
    );
    let original = fs::read(dir.join("after.gz")).expect("original gzip");
    assert_eq!(saved["bytes_written"], original.len().to_string());
    assert!(
        fs::read(dir.join("exported.gz")).expect("exported gzip") == original,
        "gzip bytes changed during export"
    );

    let mut oversized = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    io::copy(&mut io::repeat(b'a').take(LIMIT + 1), &mut oversized)
        .expect("oversized decoded text");
    let oversized = oversized.finish().expect("gzip trailer");
    let refuses = ok(
        dir,
        &["payload", "diff", "before.gz", "-"],
        Some(&oversized),
    );
    assert_eq!(refuses["payload"]["status"], "unavailable");
    assert_eq!(
        refuses["payload"]["reason"],
        "Selected message: body exceeds the 64 MiB per-message comparison limit"
    );
    assert!(refuses["payload"].get("lines").is_none());
}

fn ok(directory: &Path, args: &[&str], stdin: Option<&[u8]>) -> Value {
    let output = invoke(directory, args, stdin);
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stderr, [] as [u8; 0]);
    let decoded: Value = serde_json::from_slice(&output.stdout).expect("versioned JSON");
    assert_eq!(decoded["schema_version"], 1);
    assert_eq!(decoded["command"], format!("payload.{}", args[1]));
    assert_eq!(decoded["status"], "ok");
    assert_eq!(decoded["count"], 1);
    decoded["items"][0].clone()
}

fn error(directory: &Path, args: &[&str], input: Option<&[u8]>, code: i32, kind: &str) {
    let output = invoke(directory, args, input);
    assert_eq!(output.status.code(), Some(code), "{args:?}");
    let record: Value = serde_json::from_slice(&output.stdout).expect("versioned error");
    assert_eq!(record["status"], "error");
    assert_eq!(record["error"]["kind"], kind);
    assert_eq!(record["schema_version"], 1);
    assert!(!String::from_utf8_lossy(&output.stderr).contains("sensitive-canary"));
}

#[test]
fn payload_commands_reject_apply_without_creating_a_file() {
    let temporary = tempfile::tempdir().expect("test directory");
    let dir = temporary.path();
    fs::write(dir.join("input"), b"data").expect("input");
    for args in [
        &["payload", "inspect", "input", "--apply"][..],
        &["payload", "find", "input", "data", "--apply"],
        &["payload", "diff", "input", "input", "--apply"],
        &[
            "payload",
            "export",
            "input",
            "--destination",
            "output",
            "--apply",
        ],
    ] {
        let output = invoke(dir, args, None);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert_eq!(output.stdout, [] as [u8; 0]);
        assert!(!dir.join("output").exists());
    }
}

#[test]
fn payload_inspects_json_and_selects_a_tree_path() {
    let temporary = tempfile::tempdir().expect("test directory");
    let dir = temporary.path();
    let json = br#"{"order":{"line.items":[{"id":184467440737095516161,"text":"SKU-42"}]}}"#;
    fs::write(dir.join("body.json"), json).expect("JSON fixture");
    let text = ok(dir, &["payload", "inspect", "body.json"], None);
    assert_eq!(text["language"], "json");
    assert!(
        text["text"]
            .as_str()
            .expect("preview")
            .contains("\n  \"order\": {")
    );
    let raw = ok(
        dir,
        &["payload", "inspect", "-", "--view", "raw"],
        Some(json),
    );
    assert_eq!(raw["text"].as_str().expect("raw").as_bytes(), json);

    let tree = ok(
        dir,
        &["payload", "inspect", "body.json", "--view", "tree"],
        None,
    );
    let rows = tree["rows"].as_array().expect("tree labels");
    assert!(
        rows.iter()
            .any(|row| row["path"] == r#"$.order["line.items"][0].id"#)
    );
    let selected = ok(
        dir,
        &[
            "payload",
            "inspect",
            "body.json",
            "--view",
            "tree",
            "--json-path",
            r#"$.order["line.items"][0].id"#,
        ],
        None,
    );
    assert_eq!(selected["value"].to_string(), "184467440737095516161");
    let searched = ok(
        dir,
        &["payload", "find", "body.json", "--view", "tree", "SKU-42"],
        None,
    );
    assert_eq!(searched["scope"], "tree_labels");
    assert_eq!(searched["matches"].as_array().expect("hits").len(), 1);
    error(
        dir,
        &[
            "payload",
            "inspect",
            "body.json",
            "--view",
            "tree",
            "--json-path",
            "$..sensitive-canary",
        ],
        None,
        2,
        "invalid_input",
    );
}

#[test]
fn payload_inspects_xml_binary_and_malformed_stdin() {
    let temporary = tempfile::tempdir().expect("test directory");
    let dir = temporary.path();
    let xml = b"<order><state>ready</state></order>";
    let pretty = ok(
        dir,
        &["payload", "inspect", "-", "--language", "xml"],
        Some(xml),
    );
    assert_eq!(pretty["text"], "<order>\n  <state>ready</state>\n</order>");
    let plain = ok(
        dir,
        &["payload", "inspect", "-", "--language", "plain"],
        Some(xml),
    );
    assert_eq!(plain["text"].as_str().expect("plain").as_bytes(), xml);
    error(
        dir,
        &["payload", "inspect", "-", "--language", "xml"],
        Some(b"<bad>sensitive-canary"),
        4,
        "unsupported",
    );

    let malformed = b"{bad: sensitive-canary}";
    let text = ok(dir, &["payload", "inspect", "-"], Some(malformed));
    assert_eq!(
        text["text"]
            .as_str()
            .expect("readable malformed")
            .as_bytes(),
        malformed
    );
    error(
        dir,
        &["payload", "inspect", "-", "--view", "tree"],
        Some(malformed),
        4,
        "unsupported",
    );
    error(
        dir,
        &["payload", "inspect", "-", "--input-format", "template"],
        Some(malformed),
        2,
        "invalid_input",
    );
    let binary = [0xff, 0x00, 0x8b, 0xfe];
    error(
        dir,
        &["payload", "inspect", "-"],
        Some(&binary),
        4,
        "unsupported",
    );
    let hex = ok(
        dir,
        &["payload", "inspect", "-", "--view", "hex"],
        Some(&binary),
    );
    assert!(hex["text"].as_str().expect("hex").contains("ff 00 8b fe"));
    let mut two_pages = vec![0xff; 4096];
    two_pages.extend(binary);
    let tail = ok(
        dir,
        &["payload", "inspect", "-", "--view", "hex", "--page", "2"],
        Some(&two_pages),
    );
    assert_eq!(tail["start_byte"], 4096);
    assert_eq!(tail["end_byte"], 4100);
    assert!(
        tail["text"]
            .as_str()
            .expect("hex tail")
            .starts_with("00001000")
    );
    let result = invoke(
        dir,
        &[
            "--output", "jsonl", "payload", "find", "-", "--view", "hex", "ff 00",
        ],
        Some(&binary),
    );
    assert!(result.status.success());
    let rows: Vec<Value> = String::from_utf8(result.stdout)
        .expect("UTF-8")
        .lines()
        .map(|line| serde_json::from_str(line).expect("JSON record"))
        .collect();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["schema_version"], 1);
    assert_eq!(rows[0]["type"], "item");
    assert_eq!(rows[0]["item"]["matches"][0]["page"], 1);
    assert_eq!(rows[1]["type"], "status");
    assert_eq!(rows[1]["command"], "payload.find");
}

fn inspect_layers(dir: &Path, gzip: &[u8]) {
    let encoded = STANDARD.encode(gzip);
    let found = ok(
        dir,
        &[
            "payload",
            "inspect",
            "-",
            "--layers",
            "base64,gzip",
            "--node",
            "last",
        ],
        Some(encoded.as_bytes()),
    );
    assert_eq!(found["layers"][0]["bytes"], encoded.len());
    assert_eq!(found["layers"][1]["bytes"], gzip.len());
    assert_eq!(found["layers"][2]["bytes"], 1_400_000);
    assert_eq!(found["hits"][0]["path"], "$.last");
    assert_eq!(found["hits"][0]["page"], 43);
    assert!(!found.to_string().contains("roadmap-hit"));
    let original = ok(
        dir,
        &["payload", "inspect", "-", "--layers", "original"],
        Some(encoded.as_bytes()),
    );
    assert_eq!(original["text"], encoded);
    let xml = format!("<root>{}<last>value</last></root>", "界".repeat(20_000));
    let found = ok(
        dir,
        &["payload", "inspect", "-", "--node", "last", "--context"],
        Some(xml.as_bytes()),
    );
    assert_eq!(found["hits"][0]["page"], 2);
    assert!(
        found["hits"][0]["context"]
            .as_str()
            .expect("context")
            .contains("<last>value")
    );
    let rejected = invoke(
        dir,
        &["payload", "inspect", "-", "--layers", "base64"],
        Some(b"sensitive-canary!!"),
    );
    assert!(!rejected.status.success());
    for output in [rejected.stdout, rejected.stderr] {
        assert!(!String::from_utf8_lossy(&output).contains("sensitive-canary"));
    }
}

#[test]
fn payload_gzip_pages_find_and_export_keep_original_bytes() {
    let temporary = tempfile::tempdir().expect("test directory");
    let dir = temporary.path();
    let first = r#"{"first":"roadmap-hit","data":""#;
    let last = r#"","last":"roadmap-hit"}"#;
    let json = format!(
        "{first}{}{last}",
        "a".repeat(1_400_000 - first.len() - last.len())
    );
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder.write_all(json.as_bytes()).expect("compress");
    let gzip = encoder.finish().expect("gzip fixture");
    fs::write(dir.join("body.gz"), &gzip).expect("input file");
    inspect_layers(dir, &gzip);
    let page = ok(
        dir,
        &["payload", "inspect", "body.gz", "--page", "43"],
        None,
    );
    assert_eq!(page["representation_bytes"], 1_400_000);
    assert_eq!(page["pages"], 43);
    assert_eq!(page["start_byte"], 1_376_256);
    assert_eq!(page["end_byte"], 1_400_000);
    assert_eq!(page["text"], &json[1_376_256..]);
    let find = ok(dir, &["payload", "find", "body.gz", "roadmap-hit"], None);
    let offsets = json
        .match_indices("roadmap-hit")
        .map(|(offset, _)| offset)
        .collect::<Vec<_>>();
    assert_eq!(
        find["matches"],
        json!([
            {"page": 1, "start_byte": offsets[0], "end_byte": offsets[0] + 11},
            {"page": 43, "start_byte": offsets[1], "end_byte": offsets[1] + 11},
        ])
    );
    assert_eq!(find["capped"], false);
    let export = ok(
        dir,
        &["payload", "export", "-", "--destination", "saved.gz"],
        Some(&gzip),
    );
    assert_eq!(export["bytes_written"], gzip.len().to_string());
    assert_eq!(fs::read(dir.join("saved.gz")).expect("saved file"), gzip);
    error(
        dir,
        &["payload", "export", "-", "--destination", "saved.gz"],
        Some(b"should not overwrite"),
        4,
        "failed",
    );
    assert_eq!(
        fs::read(dir.join("saved.gz")).expect("unchanged file"),
        gzip
    );
    let mixed_members = [gzip.as_slice(); 2].concat();
    let preview = ok(
        dir,
        &["payload", "inspect", "-", "--page", "43"],
        Some(&mixed_members),
    );
    assert_eq!(preview["partial"], true);
    let unavailable = ok(
        dir,
        &["payload", "diff", "body.gz", "-"],
        Some(&mixed_members),
    );
    assert_eq!(unavailable["payload"]["status"], "unavailable");

    let repeated = "match ".repeat(4097);
    let find = ok(
        dir,
        &["payload", "find", "-", "match"],
        Some(repeated.as_bytes()),
    );
    assert_eq!(find["capped"], true);
    assert_eq!(find["matches"].as_array().expect("hits").len(), 4096);
}

#[test]
fn payload_exports_typed_templates_and_one_multipart_peek_capture() {
    let temporary = tempfile::tempdir().expect("test directory");
    let dir = temporary.path();
    let bytes = [b"\xff\x00".as_slice(), b"\x80\xfe\x01"].concat();
    let capture = json!({
        "schema_version": 1, "command": "message.peek", "type": "item", "item": {
            "message_id": "delivery-1", "partition_key": "east", "reply_to_session_id": "reply",
            "body_format": "data", "body_size_bytes": bytes.len(),
            "payload": {"encoding": "base64", "data": STANDARD.encode(&bytes)},
            "time_to_live": {"seconds": "1", "nanoseconds": 250_000_000},
            "application_properties": [
                {"name": "int", "value": {"type": "int", "value": 3}},
                {"name": "string", "value": {"type": "string", "value": "3"}},
                {"name": "wide", "value": {"type": "ulong", "value": u64::MAX.to_string()}},
            ]
        }
    });
    let capture = serde_json::to_vec(&capture).expect("capture");
    ok(
        dir,
        &[
            "payload",
            "export",
            "-",
            "--input-format",
            "capture",
            "--kind",
            "template",
            "--destination",
            "message.sift-message.json",
        ],
        Some(&capture),
    );
    let template_path = dir.join("message.sift-message.json");
    let template = fs::read_to_string(template_path).expect("exported template");
    let value: Value = serde_json::from_str(&template).expect("template JSON");
    assert_eq!(value["version"], 3);
    let outbound = MessageFile::from_json(&template)
        .expect("portable template")
        .to_outbound()
        .expect("typed message");
    assert_eq!(outbound.payload(), bytes);
    assert_eq!(outbound.message_id.as_deref(), Some("delivery-1"));
    assert_eq!(outbound.partition_key.as_deref(), Some("east"));
    assert_eq!(outbound.time_to_live.expect("TTL").as_millis(), 1250);
    assert_eq!(
        outbound.application_properties[2].1,
        sift_core::message::PropertyValue::Ulong(u64::MAX)
    );
    ok(
        dir,
        &[
            "payload",
            "export",
            "message.sift-message.json",
            "--input-format",
            "template",
            "--destination",
            "body.bin",
        ],
        None,
    );
    assert_eq!(
        fs::read(dir.join("body.bin")).expect("original bytes"),
        bytes
    );
    ok(
        dir,
        &[
            "payload",
            "export",
            "-",
            "--input-format",
            "capture",
            "--destination",
            "capture.bin",
        ],
        Some(&capture),
    );
    assert_eq!(
        fs::read(dir.join("capture.bin")).expect("captured bytes"),
        bytes
    );
}

#[test]
fn payload_diff_distinguishes_typed_properties_without_readable_bodies() {
    let temporary = tempfile::tempdir().expect("test directory");
    let dir = temporary.path();
    let mut changed = json!({
        "format": "sift-message", "version": 3,
        "body": {"encoding": "base64", "data": STANDARD.encode([0xff, 0x00])},
        "application_properties": [{"name": "int", "value": {"type": "int", "value": 3}}],
    });
    fs::write(
        dir.join("message.sift-message.json"),
        serde_json::to_vec(&changed).expect("typed template"),
    )
    .expect("fixture file");
    changed["application_properties"][0]["value"] = json!("3");
    let changed = serde_json::to_vec(&changed).expect("changed template");
    let comparison = ok(
        dir,
        &[
            "payload",
            "diff",
            "message.sift-message.json",
            "-",
            "--before-format",
            "template",
            "--after-format",
            "template",
        ],
        Some(&changed),
    );
    assert_eq!(comparison["payload"]["status"], "unavailable");
    assert_eq!(
        comparison["properties"]["changes"],
        json!([
            {"scope": "application", "name": "int", "before": {"type": "int", "value": 3}, "after": {"type": "string", "value": "3"}}
        ])
    );
}

#[test]
fn payload_rejects_structured_views_of_incomplete_gzip() {
    let temporary = tempfile::tempdir().expect("test directory");
    let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gzip.write_all(br#"{"id":1}"#).expect("JSON");
    let member = gzip.finish().expect("gzip trailer");
    let mixed = member.repeat(2);
    for args in [
        &["payload", "inspect", "-", "--view", "tree"][..],
        &["payload", "find", "-", "--view", "tree", "id"],
        &["payload", "inspect", "-", "--language", "json"],
    ] {
        error(temporary.path(), args, Some(&mixed), 4, "unsupported");
    }
}

#[test]
fn payload_diff_compares_instants_and_rejects_ambiguous_property_sets() {
    let temporary = tempfile::tempdir().expect("test directory");
    let dir = temporary.path();
    let mut message = json!({
        "format": "sift-message", "version": 3,
        "body": {"encoding": "utf8", "data": "same"},
        "scheduled_enqueue_time": "2026-12-09T18:00:00Z",
        "application_properties": [{"name": "k", "value": "current"}],
    });
    fs::write(dir.join("before"), message.to_string()).expect("template");
    let compare = |after: &Value| {
        ok(
            dir,
            &[
                "payload",
                "diff",
                "before",
                "-",
                "--before-format",
                "template",
                "--after-format",
                "template",
            ],
            Some(after.to_string().as_bytes()),
        )
    };
    message["scheduled_enqueue_time"] = json!("2026-12-09T13:00:00-05:00");
    assert_eq!(compare(&message)["properties"]["status"], "identical");
    message["scheduled_enqueue_time"] = json!("2026-12-09T13:00:00.001-05:00");
    assert_eq!(compare(&message)["properties"]["status"], "changed");
    message["application_properties"] = json!([
        {"name": "k", "value": "old"}, {"name": "k", "value": "current"}
    ]);
    let result = compare(&message);
    assert_eq!(result["properties"]["status"], "unavailable");
    assert_eq!(result["payload"]["status"], "identical");
}

#[test]
fn payload_diff_uses_a_per_body_limit_and_bounded_output() {
    const LIMIT: u64 = 64 * 1024 * 1024;
    let temporary = tempfile::tempdir().expect("test directory");
    let dir = temporary.path();
    let block = vec![b'x'; 64 * 1024];
    for (name, suffix) in [("before.txt", "é"), ("after.txt", "ê")] {
        let mut file = File::create(dir.join(name)).expect("fixture file");
        for _ in 0..LIMIT / block.len() as u64 {
            file.write_all(&block).expect("64 MiB fixture");
        }
        file.seek(SeekFrom::End(-2)).expect("last code point");
        file.write_all(suffix.as_bytes()).expect("UTF-8 suffix");
    }
    let output = invoke(dir, &["payload", "diff", "before.txt", "after.txt"], None);
    assert!(output.status.success());
    assert!(output.stdout.len() < 1024);
    let result: Value = serde_json::from_slice(&output.stdout).expect("JSON");
    assert_eq!(result["schema_version"], 1);
    let payload = &result["items"][0]["payload"];
    assert_eq!(payload["status"], "partial");
    assert_eq!(payload["first_difference_byte"], LIMIT);
    assert_eq!(
        payload["lines"].as_array().expect("bounded context").len(),
        2
    );
    assert!(
        payload["lines"][0]["text"]
            .as_str()
            .expect("old preview")
            .contains('é')
    );
    assert!(
        payload["lines"][1]["text"]
            .as_str()
            .expect("new preview")
            .contains('ê')
    );
    File::create(dir.join("oversize"))
        .expect("oversize fixture")
        .set_len(LIMIT + 1)
        .expect("sparse size");
    error(
        dir,
        &["payload", "diff", "oversize", "after.txt"],
        None,
        2,
        "invalid_input",
    );

    fs::write(dir.join("small.json"), br#"{"before":1}"#).expect("small fixture");
    let same = ok(
        dir,
        &["payload", "diff", "small.json", "-"],
        Some(br#"{ "before" : 1 }"#),
    );
    assert_eq!(same["payload"]["status"], "identical");
    assert_eq!(same["properties"]["status"], "unavailable");
    let changed = ok(
        dir,
        &["payload", "diff", "small.json", "-"],
        Some(br#"{"before":2}"#),
    );
    assert_eq!(changed["payload"]["status"], "changed");
    error(
        dir,
        &["payload", "diff", "-", "-"],
        None,
        2,
        "invalid_input",
    );
}
