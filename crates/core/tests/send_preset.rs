#![allow(clippy::unwrap_used)]

use sift_core::config::ProfileEnvironment::{Dev, Staging};
use sift_core::message::{OutboundMessage, PropertyValue};
use sift_core::send_preset::Preset;
use uuid::Uuid;

const EXAMPLE: &str = include_str!("../../../docs/examples/dispatch.sift-preset.json");
const PROFILE: Uuid = Uuid::from_u128(0x0000_0000_0000_4000_8000_0000_0000_0001);
const INPUT: &[u8] = b" {\"header\":{\"unit\":\"orchard\",\"class\":\"rush\"}}\r\n";

fn draft() -> OutboundMessage {
    OutboundMessage {
        raw_bytes: Some(INPUT.to_vec()),
        content_type: Some("application/json".into()),
        ..OutboundMessage::default()
    }
}

#[test]
fn example_reuses_bindings_without_touching_json_bytes() {
    let preset = Preset::read(EXAMPLE.as_bytes()).unwrap();
    let resolve = || {
        preset
            .resolve(PROFILE, Some(Staging), Some("sample.json"), draft())
            .unwrap()
    };
    let result = resolve();
    let message = &result.message;
    assert_eq!(message.payload(), INPUT);
    assert_eq!(message.subject.as_deref(), Some("rush"));
    let id = message.correlation_id.as_deref().unwrap();
    assert_eq!(id.len(), 26);
    let alphabet = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
    assert!(id.bytes().all(|c| alphabet.contains(&c)));
    assert_ne!(message.correlation_id, resolve().message.correlation_id);
    assert!(Uuid::parse_str(message.message_id.as_deref().unwrap()).is_ok());
    for (key, expected) in [
        ("request", id.into()),
        ("filename", "sample.json".into()),
        ("extension", "json".into()),
        ("media", "application/json".into()),
        ("unit", "orchard".into()),
        ("document_kind", "priority dispatch".into()),
        ("priority", PropertyValue::Int(2)),
        ("express", PropertyValue::Bool(true)),
    ] {
        let pair = (key.into(), expected);
        assert!(message.application_properties.contains(&pair));
    }
}

#[test]
fn one_uuid_per_resolution_and_no_binary_decoding() {
    let json = r#"{
        "version":1,"alias":"short","environment":"staging",
        "profile_id":"00000000-0000-4000-8000-000000000001",
        "destination":{"queue":"events"},"fields":[
            {"key":"correlation_id","source":"uuid"},
            {"key":"app.reference","source":"uuid","kind":"uuid"}
        ]
    }"#;
    let preset = Preset::read(json.as_bytes()).unwrap();
    let bytes = vec![0x1f, 0x8b, 0xff, 0];
    let input = OutboundMessage {
        raw_bytes: Some(bytes.clone()),
        ..OutboundMessage::default()
    };
    let result = preset.resolve(PROFILE, Some(Staging), None, input).unwrap();
    assert_eq!(result.message.payload(), bytes);
    let uuid = Uuid::parse_str(result.message.correlation_id.as_deref().unwrap()).unwrap();
    let request = PropertyValue::Uuid(uuid);
    assert_eq!(result.message.application_properties[0].1, request);
}

#[test]
fn typed_overrides_and_conditional_omissions_are_explicit() {
    let preset = Preset::read(EXAMPLE.as_bytes()).unwrap();
    let mut input = draft();
    input.raw_bytes = Some(br#"{"header":{"unit":"east","class":"standard"}}"#.to_vec());
    input.application_properties = vec![("priority".into(), PropertyValue::Int(9))];
    let result = preset
        .resolve(PROFILE, Some(Staging), Some("file"), input)
        .unwrap();
    let rows = result.review;
    let class = rows
        .iter()
        .find(|row| row.key == "app.document_kind")
        .unwrap();
    assert_eq!(class.value, Some("regular dispatch".into()));
    for key in ["app.extension", "app.express"] {
        assert!(rows.iter().any(|row| row.key == key && row.value.is_none()));
    }
    let priority = rows.iter().find(|row| row.key == "app.priority").unwrap();
    let mut conflicting = draft();
    conflicting.raw_bytes = Some(br#"{"header":{"unit":"east","class":"normal"}}"#.to_vec());
    conflicting.application_properties = vec![("express".into(), PropertyValue::Bool(true))];
    let conflict = preset.resolve(PROFILE, Some(Staging), Some("file"), conflicting);
    assert!(conflict.is_err());
    assert_eq!(priority.origin, "draft override");
    assert_eq!(priority.value, Some(PropertyValue::Int(9)));
}

#[test]
fn even_shortcuts_bound_input_draft_count_and_resolved_metadata() {
    use sift_core::send_preset::{
        MAX_INPUT, MAX_METADATA, MAX_PROPERTIES, OVER_BUDGET, read_input,
    };

    let json = r#"{
        "version":1,"alias":"short","environment":"staging",
        "profile_id":"00000000-0000-4000-8000-000000000001",
        "destination":{"queue":"events"},"fields":[]
    }"#;
    let preset = Preset::read(json.as_bytes()).unwrap();
    let resolve = |input| preset.resolve(PROFILE, Some(Staging), None, input);
    let bytes = vec![0; MAX_INPUT + 1];
    assert_eq!(read_input(bytes.as_slice()).unwrap_err(), OVER_BUDGET);
    let mut input = draft();
    input.raw_bytes = Some(bytes);
    assert_eq!(resolve(input).unwrap_err(), OVER_BUDGET);
    let mut input = draft();
    input.application_properties = (0..=MAX_PROPERTIES)
        .map(|n| (n.to_string(), PropertyValue::Bool(true)))
        .collect();
    assert_eq!(resolve(input).unwrap_err(), OVER_BUDGET);
    let mut input = draft();
    input.subject = Some("a".repeat(MAX_METADATA));
    assert_eq!(resolve(input).unwrap_err(), OVER_BUDGET);
    let mut input = draft();
    input.subject = Some(" rush ".into());
    let result = resolve(input).unwrap();
    assert_eq!(result.message.subject.as_deref(), Some(" rush "));
    let preset = Preset::read(EXAMPLE.as_bytes()).unwrap();
    let mut input = draft();
    input.reply_to = Some("b".repeat(MAX_METADATA - 20));
    let result = preset.resolve(PROFILE, Some(Staging), Some("file.json"), input);
    assert_eq!(result.unwrap_err(), OVER_BUDGET);
}

#[test]
fn invalid_routes_missing_fields_and_collisions_block_resolution() {
    for bad in [
        EXAMPLE.replace("dispatch.events", "../events"),
        EXAMPLE.replace("topic", "subscription"),
        EXAMPLE.replace("app.media", "app.UNIT"),
        EXAMPLE.replace("/header/unit", "/bad~9"),
        EXAMPLE.replace("\"version\": 1", "\"version\": 2"),
        EXAMPLE.replace("\"alias\"", "\"script\""),
    ] {
        assert!(Preset::read(bad.as_bytes()).is_err());
    }
    let preset = Preset::read(EXAMPLE.as_bytes()).unwrap();
    assert!(preset.check_profile(Uuid::nil(), Some(Staging)).is_err());
    assert!(preset.check_profile(PROFILE, Some(Dev)).is_err());
    assert!(preset.check_profile(PROFILE, None).is_err());
    let resolve = |input| preset.resolve(PROFILE, Some(Staging), Some("a.json"), input);
    let mut missing = draft();
    missing.raw_bytes = Some(b"{}".to_vec());
    assert!(resolve(missing).is_err());
    for key in ["priority", "unit", "UNIT"] {
        let mut input = draft();
        input.application_properties = vec![(key.into(), "other".into())];
        assert!(resolve(input).is_err());
    }
}
