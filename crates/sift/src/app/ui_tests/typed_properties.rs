use sift_core::message::{OutboundMessage, PropertyValue};

use super::*;

#[test]
fn composer_changes_the_wire_type_without_changing_the_text() {
    let mut desktop = Desktop::new();
    let target = EntityPath::Queue(QUEUE.into());
    let mut dialog = SendDialog::new(FIRST, target);
    dialog.load_message(OutboundMessage {
        body: "test routing".into(),
        application_properties: vec![("route".into(), "true".into())],
        partition_key: Some("east".into()),
        reply_to_session_id: Some("order-reply".into()),
        ..OutboundMessage::default()
    });
    desktop.app.send_dialog = Some(dialog);
    desktop.idle();

    let content_type = desktop
        .node(Role::TextInput, "e.g. application/json")
        .unwrap()
        .bounds()
        .unwrap();
    assert!(content_type.x1 - content_type.x0 >= 150.0);
    desktop.click(Role::ComboBox, "String");
    desktop.click(Role::Button, "Boolean");
    desktop.button(&format!("{} Send", icon(Icon::Send)));
    let Command::SendMessages { messages, .. } = desktop.one_command() else {
        panic!("expected a send");
    };
    assert_eq!(
        messages[0].application_properties,
        [("route".into(), PropertyValue::Bool(true))]
    );
    assert_eq!(messages[0].partition_key.as_deref(), Some("east"));
    assert_eq!(
        messages[0].reply_to_session_id.as_deref(),
        Some("order-reply")
    );
}
