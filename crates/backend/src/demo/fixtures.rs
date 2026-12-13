use std::collections::HashMap;

use crate::{EntityPath, MessageSource};
use sift_core::{body::decode, message::SiftMessage};

use super::sample_message;

pub const PAYLOAD_LAB: &str = "payload-lab";

const XML: &[u8] =
    br#"<?xml version="1.0"?><shipment id="S-042"><item sku="N-042" quantity="12"/></shipment>"#;
// gzip (mtime 0) of {"event":"inventory.recounted","sku":"N-042","available":12}.
const GZIP_JSON: &[u8] = &[
    0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0xff, 0xab, 0x56, 0x4a, 0x2d, 0x4b, 0xcd,
    0x2b, 0x51, 0xb2, 0x52, 0xca, 0xcc, 0x03, 0x31, 0xf2, 0x8b, 0x2a, 0xf5, 0x8a, 0x52, 0x93, 0xf3,
    0x4b, 0xf3, 0x4a, 0x52, 0x53, 0x94, 0x74, 0x94, 0x8a, 0xb3, 0x4b, 0x81, 0x72, 0x7e, 0xba, 0x06,
    0x26, 0x46, 0x40, 0x5e, 0x62, 0x59, 0x62, 0x66, 0x4e, 0x62, 0x52, 0x4e, 0xaa, 0x92, 0x95, 0xa1,
    0x51, 0x2d, 0x00, 0x19, 0x77, 0x81, 0xc7, 0x3c, 0x00, 0x00, 0x00,
];
// Base64 of {"event":"label.created","format":"PDF"}.
const BASE64_JSON: &[u8] = b"eyJldmVudCI6ImxhYmVsLmNyZWF0ZWQiLCJmb3JtYXQiOiJQREYifQ==";
const BINARY: &[u8] = b"\0\xff\x81SIFT\x03\x04\x05\xff";
const MALFORMED_XML: &[u8] = b"<shipment><item sku=\"N-042\"></shipment>";

pub(super) fn seed_payload_lab(messages: &mut HashMap<MessageSource, Vec<SiftMessage>>) {
    let path = EntityPath::Queue(PAYLOAD_LAB.to_owned());
    let active = [
        (801, "XML shipment", "application/xml", XML),
        (802, "Gzip inventory", "application/json", GZIP_JSON),
        (803, "Base64 label", "text/plain", BASE64_JSON),
        (
            804,
            "Binary scanner frame",
            "application/octet-stream",
            BINARY,
        ),
    ]
    .map(|(sequence, subject, content_type, bytes)| {
        payload(sequence, subject, content_type, bytes, None)
    });
    let dead_letters = [
        payload(
            811,
            "Malformed shipment XML",
            "application/xml",
            MALFORMED_XML,
            Some(("InvalidPayload", "The item closing tag is missing.", 1)),
        ),
        payload(
            812,
            "Expired inventory update",
            "application/json",
            GZIP_JSON,
            Some((
                "TTLExpiredException",
                "The update expired before a consumer received it.",
                0,
            )),
        ),
        payload(
            813,
            "Undeliverable scanner frame",
            "application/octet-stream",
            BINARY,
            Some((
                "MaxDeliveryCountExceeded",
                "The handler could not read the scanner format after repeated deliveries.",
                10,
            )),
        ),
    ];
    messages.insert(MessageSource::main(path.clone()), Vec::from(active));
    messages.insert(MessageSource::dead_letter(path), Vec::from(dead_letters));
}

fn payload(
    sequence: i64,
    subject: &str,
    content_type: &str,
    bytes: &[u8],
    dead_letter: Option<(&str, &str, u32)>,
) -> SiftMessage {
    let mut message = sample_message(sequence, PAYLOAD_LAB, dead_letter.is_some());
    message.subject = Some(subject.to_owned());
    message.content_type = Some(content_type.to_owned());
    message.body = decode(bytes.to_vec());
    if let Some((reason, description, deliveries)) = dead_letter {
        message.dead_letter_reason = Some(reason.to_owned());
        message.dead_letter_error_description = Some(description.to_owned());
        message.delivery_count = Some(deliveries);
    }
    message
}

#[cfg(test)]
mod tests {
    use sift_core::body::{BodyFormat, detect_base64, pretty_xml};

    use super::*;

    #[test]
    fn payload_lab_has_real_inspector_formats_and_distinct_dead_letters() {
        let mut messages = HashMap::new();
        seed_payload_lab(&mut messages);
        let path = EntityPath::Queue(PAYLOAD_LAB.to_owned());
        let active = &messages[&MessageSource::main(path.clone())];
        assert_eq!(active[0].body.format, BodyFormat::Xml);
        assert!(active[1].body.gzipped);
        assert_eq!(active[1].body.format, BodyFormat::Json);
        assert_eq!(
            detect_base64(active[2].body.text.as_deref().unwrap())
                .unwrap()
                .format,
            BodyFormat::Json,
        );
        assert_eq!(active[3].body.format, BodyFormat::Binary);
        assert_eq!(active[3].body.bytes, BINARY);
        let dlq = &messages[&MessageSource::dead_letter(path)];
        assert!(pretty_xml(dlq[0].body.text.as_deref().unwrap()).is_err());
        assert_eq!(
            dlq.iter()
                .map(|message| message.dead_letter_reason.as_deref().unwrap())
                .collect::<Vec<_>>(),
            [
                "InvalidPayload",
                "TTLExpiredException",
                "MaxDeliveryCountExceeded"
            ]
        );
    }
}
