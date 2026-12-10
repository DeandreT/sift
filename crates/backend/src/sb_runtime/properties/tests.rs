use super::*;
use crate::sb_runtime::{resubmit, to_service_bus_message};
use fe2o3_amqp_types::messaging::{
    Body, Message,
    message::__private::{Deserializable, Serializable},
};
use serde_amqp::described::Described;
use serde_amqp::descriptor::Descriptor;
use sift_core::{message::OutboundMessage, message_file::MessageFile};

#[test]
fn wire_properties_survive_templates_and_composed_resends() {
    let expected = [
        ("bool", SimpleValue::Bool(true)),
        ("int", SimpleValue::Int(3)),
        ("boolString", SimpleValue::from("true")),
        ("intString", SimpleValue::from("3")),
        ("byte", SimpleValue::Byte(-1)),
        ("short", SimpleValue::Short(i16::MIN)),
        ("long", SimpleValue::Long(i64::MIN)),
        ("ubyte", SimpleValue::Ubyte(u8::MAX)),
        ("ushort", SimpleValue::Ushort(u16::MAX)),
        ("uint", SimpleValue::Uint(u32::MAX)),
        ("ulong", SimpleValue::Ulong(u64::MAX)),
        ("float", SimpleValue::Float((-0.0_f32).into())),
        (
            "double",
            SimpleValue::Double(f64::from_bits(0x7ff8_0000_0000_0042).into()),
        ),
        ("dec32", SimpleValue::Decimal32([0x42; 4].into())),
        ("dec64", SimpleValue::Decimal64([0x12; 8].into())),
        ("dec128", SimpleValue::Decimal128([0xad; 16].into())),
        ("char", SimpleValue::Char('β')),
        (
            "time",
            SimpleValue::Timestamp(Timestamp::from_milliseconds(i64::MAX)),
        ),
        ("uuid", SimpleValue::Uuid([0x42; 16].into())),
        ("binary", SimpleValue::Binary(vec![0, 127, 255].into())),
        ("symbol", SimpleValue::Symbol("status".into())),
        ("null", SimpleValue::Null),
    ];
    let mut props = ApplicationProperties::default();
    for (key, value) in &expected {
        props.0.insert((*key).into(), value.clone());
    }
    let original_bytes = serde_amqp::to_vec(&props).unwrap();
    let decoded: ApplicationProperties = serde_amqp::from_slice(&original_bytes).unwrap();
    let scheduled = time::macros::datetime!(2027-01-15 14:30:25.123 UTC);
    let original = OutboundMessage {
        raw_bytes: Some(vec![0, 127, 255]),
        partition_key: Some("partition 01 ".into()),
        reply_to_session_id: Some("reply 01 ".into()),
        scheduled_enqueue_time: Some(scheduled),
        application_properties: incoming(Some(&decoded)),
        ..OutboundMessage::default()
    };
    let template = MessageFile::from_outbound(&original).to_json().unwrap();
    let restored = MessageFile::from_json(&template)
        .unwrap()
        .to_outbound()
        .unwrap();
    assert_eq!(
        original.application_properties,
        restored.application_properties
    );
    let sent = to_service_bus_message(&restored).unwrap();
    let encoded = serde_amqp::to_vec(&Serializable(sent.raw_amqp_message().clone())).unwrap();
    let Deserializable(wire): Deserializable<Message<Body<Value>>> =
        serde_amqp::from_slice(&encoded).unwrap();
    let annotations = wire.message_annotations.as_ref();
    assert_eq!(partition_key(annotations).as_deref(), Some("partition 01 "));
    assert_eq!(scheduled_enqueue_time(annotations), Some(scheduled));
    assert_eq!(enqueued_sequence_number(annotations), None);
    assert_eq!(
        wire.properties.unwrap().reply_to_group_id.as_deref(),
        Some("reply 01 ")
    );
    assert_eq!(
        serde_amqp::to_vec(&wire.application_properties.unwrap()).unwrap(),
        original_bytes,
        "the wire encodings also distinguish signed zero and NaN payload bits"
    );
    let Body::Data(data) = wire.body else {
        panic!("expected binary data")
    };
    assert_eq!(data[0].0.as_ref(), &[0, 127, 255]);

    let mut annotations = MessageAnnotations::default();
    annotations.insert("x-opt-enqueue-sequence-number".into(), Value::Long(0));
    assert_eq!(enqueued_sequence_number(Some(&annotations)), Some(0));
}

#[test]
fn described_value_is_retained_but_only_raw_replay_can_send_it() {
    let value = SimpleValue::Described(Box::new(Described {
        descriptor: Descriptor::Code(0x123),
        value: Value::String("opaque".into()),
    }));
    let raw = Message::builder()
        .application_properties(
            ApplicationProperties::builder()
                .insert("opaque", value.clone())
                .build(),
        )
        .data(vec![0, 255])
        .build();
    let raw = Message {
        body: Body::from(raw.body),
        ..raw
    };
    let (replay, _) = resubmit::copy_message(&raw).unwrap();
    assert_eq!(
        replay.application_properties().unwrap().get("opaque"),
        Some(&value)
    );
    let composed = OutboundMessage {
        application_properties: incoming(raw.application_properties.as_ref()),
        ..OutboundMessage::default()
    };
    assert_eq!(
        composed.application_properties[0].1,
        PropertyValue::Described(serde_amqp::to_vec(&value).unwrap())
    );
    assert!(
        to_service_bus_message(&composed)
            .unwrap_err()
            .message
            .contains("described")
    );
}
