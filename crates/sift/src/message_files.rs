//! Message payload and reusable template serialization, naming, and native
//! file-dialog integration.

use sift_core::body::BodyFormat;
use sift_core::message::{OutboundMessage, SiftMessage};
use sift_core::message_file::MessageFile;

#[cfg(not(target_arch = "wasm32"))]
use crate::ui::send_dialog::SendDialog;

/// Default filename for a template exported directly from the send composer.
pub const COMPOSED_TEMPLATE_FILE_NAME: &str = "message.sift-message.json";

/// MIME type used for `.sift-message.json` template downloads.
pub const TEMPLATE_MIME_TYPE: &str = "application/json;charset=utf-8";

/// Parse and validate a `.sift-message.json` template string.
pub fn parse_template_json(json: &str) -> Result<OutboundMessage, String> {
    MessageFile::from_json(json)
        .map_err(|error| error.to_string())
        .and_then(|file| file.to_outbound().map_err(|error| error.to_string()))
}

/// Parse and validate raw UTF-8 bytes of a `.sift-message.json` template file.
pub fn parse_template_bytes(bytes: &[u8]) -> Result<OutboundMessage, String> {
    let json = std::str::from_utf8(bytes)
        .map_err(|_| "Message template must be valid UTF-8 JSON.".to_owned())?;
    parse_template_json(json)
}

/// Serialize a composed outbound message into a `.sift-message.json` template.
pub fn serialize_outbound_template(message: &OutboundMessage) -> Result<String, String> {
    MessageFile::from_outbound(message)
        .to_json()
        .map_err(|error| error.to_string())
}

/// Serialize an inspected message into a `.sift-message.json` template.
pub fn serialize_message_template(message: &SiftMessage) -> Result<String, String> {
    MessageFile::from_message(message)
        .to_json()
        .map_err(|error| error.to_string())
}

/// Raw bytes to export when saving an inspected message's body.
pub fn body_bytes(message: &SiftMessage) -> &[u8] {
    if message.body.bytes.is_empty() {
        message.body.text.as_deref().unwrap_or_default().as_bytes()
    } else {
        &message.body.bytes
    }
}

/// Suggested filename for saving an inspected message's body.
pub fn body_file_name(message: &SiftMessage) -> String {
    format!("{}.{}", file_stem(message), body_extension(message))
}

/// Suggested MIME type for downloading an inspected message's body.
pub fn body_mime_type(message: &SiftMessage) -> &'static str {
    if message.body.gzipped {
        return "application/gzip";
    }
    match message.body.format {
        BodyFormat::Json => "application/json;charset=utf-8",
        BodyFormat::Xml => "application/xml;charset=utf-8",
        BodyFormat::Text | BodyFormat::AmqpValue => "text/plain;charset=utf-8",
        BodyFormat::Binary | BodyFormat::Empty => "application/octet-stream",
    }
}

/// Suggested filename for saving an inspected message as a reusable template.
pub fn template_file_name(message: &SiftMessage) -> String {
    format!("{}.sift-message.json", file_stem(message))
}

#[cfg(not(target_arch = "wasm32"))]
fn read_composer_file(dialog: &SendDialog, path: &std::path::Path) -> Result<Vec<u8>, String> {
    if dialog.has_preset() {
        let file = std::fs::File::open(path).map_err(|_| "Could not open preset input.")?;
        return sift_core::send_preset::read_input(file);
    }
    std::fs::read(path).map_err(|error| format!("Could not read '{}': {error}", path.display()))
}

#[cfg(not(target_arch = "wasm32"))]
pub fn load_payload(dialog: &mut SendDialog) {
    let Some(path) = rfd::FileDialog::new()
        .set_title("Open message payload")
        .add_filter(
            "Message payloads",
            &["json", "xml", "txt", "bin", "dat", "gz"],
        )
        .pick_file()
    else {
        return;
    };
    match read_composer_file(dialog, &path) {
        Ok(bytes) => {
            let name = path.file_name().and_then(|name| name.to_str());
            dialog.open_payload_file(name, bytes);
        }
        Err(error) => dialog.error = Some(error),
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub fn load_template(dialog: &mut SendDialog) {
    let Some(path) = rfd::FileDialog::new()
        .set_title("Open sift message template")
        .add_filter("Sift message template", &["json"])
        .pick_file()
    else {
        return;
    };
    let result = read_composer_file(dialog, &path).and_then(|bytes| parse_template_bytes(&bytes));
    match result {
        Ok(message) => dialog.load_message(message),
        Err(error) => dialog.error = Some(error),
    }
}

/// Save the current composed message. `Ok(false)` means validation failed or
/// the user cancelled the picker, so the dialog should remain open.
#[cfg(not(target_arch = "wasm32"))]
pub fn save_composed_template(dialog: &mut SendDialog) -> Result<bool, String> {
    let Some(message) = dialog.build_message() else {
        return Ok(false);
    };
    let Some(path) = rfd::FileDialog::new()
        .set_title("Save sift message template")
        .add_filter("Sift message template", &["json"])
        .set_file_name(COMPOSED_TEMPLATE_FILE_NAME)
        .save_file()
    else {
        return Ok(false);
    };
    let json = serialize_outbound_template(&message)?;
    std::fs::write(&path, json)
        .map_err(|error| format!("Could not write '{}': {error}", path.display()))?;
    dialog.error = None;
    Ok(true)
}

/// Save the selected message body. `Ok(false)` means the picker was cancelled.
#[cfg(not(target_arch = "wasm32"))]
pub fn save_body(message: &SiftMessage) -> Result<bool, String> {
    let file_name = body_file_name(message);
    let Some(path) = rfd::FileDialog::new()
        .set_title("Save message body")
        .set_file_name(file_name)
        .save_file()
    else {
        return Ok(false);
    };
    std::fs::write(&path, body_bytes(message))
        .map_err(|error| format!("Could not write '{}': {error}", path.display()))?;
    Ok(true)
}

/// Save a reusable template from the selected message. `Ok(false)` means the
/// picker was cancelled.
#[cfg(not(target_arch = "wasm32"))]
pub fn save_template(message: &SiftMessage) -> Result<bool, String> {
    let file_name = template_file_name(message);
    let Some(path) = rfd::FileDialog::new()
        .set_title("Save sift message template")
        .add_filter("Sift message template", &["json"])
        .set_file_name(file_name)
        .save_file()
    else {
        return Ok(false);
    };
    let json = serialize_message_template(message)?;
    std::fs::write(&path, json)
        .map_err(|error| format!("Could not write '{}': {error}", path.display()))?;
    Ok(true)
}

fn file_stem(message: &SiftMessage) -> String {
    let raw = message
        .message_id
        .as_deref()
        .filter(|id| !id.trim().is_empty())
        .map_or_else(
            || format!("message-{}", message.sequence_number),
            str::to_owned,
        );
    let sanitized: String = raw
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_') {
                character
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.is_empty() {
        format!("message-{}", message.sequence_number)
    } else {
        sanitized
    }
}

fn body_extension(message: &SiftMessage) -> &'static str {
    if message.body.gzipped {
        return "gz";
    }
    match message.body.format {
        BodyFormat::Json => "json",
        BodyFormat::Xml => "xml",
        BodyFormat::Text | BodyFormat::AmqpValue => "txt",
        BodyFormat::Binary | BodyFormat::Empty => "bin",
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use sift_core::body::decode;
    use sift_core::message::MessageState;

    use super::*;

    fn sample_message(id: Option<&str>, bytes: Vec<u8>) -> SiftMessage {
        SiftMessage {
            sequence_number: 7,
            message_id: id.map(str::to_owned),
            subject: Some("order.created".to_owned()),
            content_type: Some("application/json".to_owned()),
            correlation_id: Some("corr-7".to_owned()),
            session_id: Some("sess-7".to_owned()),
            partition_key: None,
            reply_to_session_id: None,
            reply_to: Some("replies".to_owned()),
            to: Some("orders".to_owned()),
            enqueued_time: None,
            expires_at: None,
            scheduled_enqueue_time: None,
            enqueued_sequence_number: None,
            time_to_live: Some(Duration::from_millis(1_500)),
            delivery_count: Some(1),
            state: MessageState::Active,
            lock_token: None,
            locked_until: None,
            dead_letter_reason: None,
            dead_letter_error_description: None,
            dead_letter_source: None,
            broker_ids: None,
            application_properties: vec![("tenant".to_owned(), "northstar".into())],
            body: decode(bytes),
        }
    }

    #[test]
    fn template_helpers_round_trip_and_reject_malformed_bytes() {
        let message = sample_message(Some("ord/7:test"), br#"{"ok":true}"#.to_vec());
        assert_eq!(body_file_name(&message), "ord_7_test.json");
        assert_eq!(body_mime_type(&message), "application/json;charset=utf-8");
        assert_eq!(template_file_name(&message), "ord_7_test.sift-message.json");
        assert_eq!(body_bytes(&message), br#"{"ok":true}"#);

        let json = serialize_message_template(&message).expect("template json");
        let parsed = parse_template_bytes(json.as_bytes()).expect("round-trip template");
        assert_eq!(parsed.message_id.as_deref(), Some("ord/7:test"));
        assert_eq!(parsed.time_to_live, Some(Duration::from_millis(1_500)));
        assert_eq!(parsed.payload(), br#"{"ok":true}"#);

        let reserialized = serialize_outbound_template(&parsed).expect("reserialize");
        assert_eq!(reserialized, json);

        assert!(parse_template_bytes(&[0xff, 0xfe, 0x00]).is_err());
        assert!(parse_template_bytes(b"{not-json").is_err());
        assert!(
            parse_template_bytes(
                br#"{"format":"other","version":1,"body":{"encoding":"utf8","data":""}}"#,
            )
            .is_err()
        );
    }
}
