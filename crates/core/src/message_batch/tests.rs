use super::*;
use crate::body::decode;
use crate::message::{MessageState, PropertyValue};

const V1: &str = r#"{"format":"sift-message","version":1,"message_id":"legacy","body":{"encoding":"utf8","data":"雪\r\ncafé"},"ttl_seconds":9,"application_properties":[{"name":"bool text","value":"true"}]}"#;
const V2: &str = r#"{"format":"sift-message","version":2,"message_id":"fractional","body":{"encoding":"utf8","data":"hello"},"ttl":{"secs":1,"nanos":500000000}}"#;
const V3: &str = r#"{"format":"sift-message","version":3,"message_id":"binary","body":{"encoding":"base64","data":"AID/AA=="},"application_properties":[{"name":"flag","value":{"type":"bool","value":true}},{"name":"count","value":{"type":"int","value":23}},{"name":"bytes","value":{"type":"binary","value":"Af8="}}]}"#;
const PREFLIGHT: &str = include_str!("fixtures/preflight.jsonl");

#[test]
fn preflight_reports_the_named_property_without_arming_an_invalid_file() {
    let invalid = PREFLIGHT.replacen(
        r#""type":"int","value":3"#,
        r#""type":"int","value":"3""#,
        1,
    );
    let array = format!("[{}]", invalid.lines().collect::<Vec<_>>().join(","));
    for (name, contents, location) in [
        ("orders.jsonl", invalid, ItemLocation::Line(2)),
        ("orders.json", array, ItemLocation::ArrayItem(2)),
    ] {
        let BatchPreflight::Blocked { preceding, issue } =
            BatchPreflight::inspect(name, contents.as_bytes())
        else {
            panic!("one bad property must block the whole file");
        };
        assert_eq!(preceding.len(), 1);
        assert_eq!(issue.location, Some(location));
        assert!(
            issue.detail.contains(r#"Custom property "attempt""#),
            "{issue}"
        );
        assert!(
            issue.detail.contains("Expected Int, found String"),
            "{issue}"
        );
        assert!(ImportedBatch::parse(contents.as_bytes()).is_err());
    }

    let BatchPreflight::Blocked { issue, .. } = BatchPreflight::inspect("export.CSV", b"a,b\n1,2")
    else {
        panic!("CSV is not a source for a send");
    };
    assert!(issue.detail.contains("export replayable JSONL"));
}

#[test]
fn reads_legacy_and_typed_templates_in_jsonl_and_json_array() {
    let jsonl = format!("\u{feff}{V1}\r\n\r\n{V2}\r\n{V3}\r\n");
    let json_array = format!("[\n{V1},\n{V2},\n{V3}\n]");
    for (bytes, location) in [
        (jsonl.as_bytes(), ItemLocation::Line(4)),
        (json_array.as_bytes(), ItemLocation::ArrayItem(3)),
    ] {
        let batch = ImportedBatch::parse(bytes).unwrap();
        let [legacy, fractional, binary] = batch.items() else {
            panic!("expected three distinct templates");
        };
        assert_eq!(legacy.message.payload(), "雪\r\ncafé".as_bytes());
        assert_eq!(legacy.message.time_to_live, Some(Duration::from_secs(9)));
        assert_eq!(
            legacy.message.application_properties,
            [("bool text".into(), "true".into())]
        );
        assert_eq!(
            fractional.message.time_to_live,
            Some(Duration::from_millis(1500))
        );
        assert_eq!(binary.location, location);
        assert_eq!(binary.message.payload(), [0, 128, 255, 0]);
        assert_eq!(
            binary.message.application_properties,
            [
                ("flag".into(), PropertyValue::Bool(true)),
                ("count".into(), PropertyValue::Int(23)),
                ("bytes".into(), PropertyValue::Binary(vec![1, 255])),
            ]
        );
    }
}

#[test]
fn rejects_bad_rows_atomically_with_input_location_and_bounded_records() {
    for (input, expected) in [
        (format!("{V1}\n\n{V3}\n{{broken"), "Line 4:"),
        (
            format!("[{V1}, {}]", V3.replace("AID/AA==", "%%%")),
            "Array item 2:",
        ),
        (format!("[{V1},\n{{broken]"), "line 2"),
        (
            format!("[{V1},\n{}]", V3.replace("\"version\":3", "\"version\":4")),
            "version 4",
        ),
        (
            format!(
                "{V1}\n{}",
                V3.replace("\"binary\",\"body\"", "\"\",\"body\"")
            ),
            "Line 2: Message ID cannot be empty",
        ),
        (
            format!(
                "{V1}\n{}",
                V1.replace("\"ttl_seconds\":9", "\"ttl_seconds\":999999999")
            ),
            "Line 2: TTL",
        ),
        (
            format!(
                "{V1}\n{}",
                V1.replace("雪\\r\\ncafé", &"x".repeat(MAX_BATCH_ITEM_BYTES))
            ),
            "Line 2: A message record exceeds",
        ),
        (format!("{V1}\n").repeat(MAX_BATCH_ROWS + 1), "Line 501:"),
        (" ".repeat(MAX_BATCH_FILE_BYTES + 1), "4 MiB"),
        ("[]".into(), "contains no messages"),
    ] {
        let error = ImportedBatch::parse(input.as_bytes()).unwrap_err();
        assert!(error.contains(expected), "expected {expected:?}: {error}");
    }
}

fn loaded(id: i64, template: &str) -> SiftMessage {
    let template = MessageFile::from_json(template)
        .unwrap()
        .to_outbound()
        .unwrap();
    SiftMessage {
        sequence_number: id,
        message_id: template.message_id.clone(),
        subject: Some(" \t=HYPERLINK(\"https://example.invalid\")".into()),
        content_type: None,
        correlation_id: None,
        session_id: None,
        partition_key: None,
        reply_to_session_id: None,
        reply_to: None,
        to: None,
        enqueued_time: Some(time::macros::datetime!(2026-12-10 00:04 UTC)),
        expires_at: None,
        scheduled_enqueue_time: None,
        enqueued_sequence_number: None,
        time_to_live: template.time_to_live,
        delivery_count: Some(3),
        state: MessageState::Active,
        lock_token: Some("sensitive-lock-token".into()),
        locked_until: None,
        dead_letter_reason: Some("☃, expired".into()),
        dead_letter_error_description: Some("\"quote\"\r\nnext line".into()),
        dead_letter_source: Some("forwarded".into()),
        broker_ids: None,
        body: decode(template.payload()),
        application_properties: template.application_properties,
    }
}

#[test]
fn captured_jsonl_round_trips_exact_bodies_and_properties_without_broker_context() {
    let rows = [loaded(21, V1), loaded(22, V3)];
    let snapshot = ExportRows::capture("orders/$DeadLetterQueue", &rows).unwrap();
    let jsonl = snapshot.encode(ExportFormat::JsonLines).unwrap();
    let text = std::str::from_utf8(&jsonl).unwrap();
    assert_eq!(text.lines().count(), 2);
    assert!(text.contains("\"dead_letter_reason\":\"☃, expired\""));
    assert!(text.contains("\"source\":\"orders/$DeadLetterQueue\""));
    assert!(!text.contains("sensitive-lock-token"));
    let imported = ImportedBatch::parse(&jsonl).unwrap();
    for (item, original) in imported.items().iter().zip(rows) {
        assert_eq!(item.message.message_id, original.message_id);
        assert_eq!(item.message.payload(), original.body.bytes);
        assert_eq!(
            item.message.application_properties,
            original.application_properties
        );
    }
}

#[test]
fn csv_quotes_every_cell_and_disarms_formulas_without_affecting_jsonl() {
    let rows = [loaded(21, V1), loaded(22, V3)];
    let snapshot = ExportRows::capture("orders", &rows).unwrap();
    let csv = String::from_utf8(snapshot.encode(ExportFormat::Csv).unwrap()).unwrap();
    assert!(csv.starts_with("\u{feff}\"Source\",\"Sequence\",\"State\","));
    assert!(csv.ends_with("\"\r\n"));
    assert!(csv.contains(r#""' 	=HYPERLINK(""https://example.invalid"")""#));
    assert!(csv.contains("\"☃, expired\",\"\"\"quote\"\"\r\nnext line\",\"forwarded\""));
    assert!(csv.contains("\"base64\",\"AID/AA==\""));
    assert!(ImportedBatch::parse(csv.as_bytes()).is_err());
    let imported =
        ImportedBatch::parse(&snapshot.encode(ExportFormat::JsonLines).unwrap()).unwrap();
    assert_eq!(imported.items()[0].message.subject, rows[0].subject);
}

#[test]
fn a_body_that_only_has_an_amqp_preview_is_not_silently_sent_as_text() {
    let mut row = loaded(7, V1);
    row.body = crate::body::DecodedBody::amqp_value("preview only".into());
    let snapshot = ExportRows::capture("orders", [&row]).unwrap();
    let jsonl = snapshot.encode(ExportFormat::JsonLines).unwrap();
    let single = MessageFile::from_json(std::str::from_utf8(&jsonl).unwrap()).unwrap();
    assert!(
        single.to_outbound().is_err(),
        "the single-template importer must also reject the preview"
    );
    assert!(
        ImportedBatch::parse(&jsonl)
            .unwrap_err()
            .contains("inspection preview")
    );
}

#[test]
fn csv_preserves_binary_body_without_literal_nul_in_any_cell() {
    let mut row = loaded(23, V1);
    row.body = decode(b"OK\0".to_vec());
    row.subject = Some("\0=1".into());
    let snapshot = ExportRows::capture("orders", [&row]).unwrap();
    let csv = String::from_utf8(snapshot.encode(ExportFormat::Csv).unwrap()).unwrap();
    assert!(!csv.contains('\0'));
    assert!(csv.contains(r#""'\u{0}=1""#));
    assert!(csv.contains(r#""base64","T0sA""#));
    let jsonl = snapshot.encode(ExportFormat::JsonLines).unwrap();
    let batch = ImportedBatch::parse(&jsonl).unwrap();
    assert_eq!(batch.items()[0].message.payload(), b"OK\0");
}
