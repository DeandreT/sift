use super::*;
use sift_backend::BatchSendReport;
use sift_core::message::PropertyValue;
use sift_core::message_batch::ImportedBatch;

#[test]
fn production_batch_reviews_target_and_count_and_never_retries_unknown_outcome() {
    let mut ui = Desktop::new();
    ui.app.connections[0].environment = Some(ProfileEnvironment::Prod);
    ui.app.config.ui.confirm_delete_typed_name = false;
    let target = EntityPath::Queue(QUEUE.into());
    let mut dialog = SendDialog::new(FIRST, target.clone());
    dialog.load_batch("fixture.jsonl".into(), ImportedBatch::parse(concat!(
        r#"{"format":"sift-message","version":1,"message_id":"first","body":{"encoding":"utf8","data":"雪\ncafé"}}"#, "\n",
        r#"{"format":"sift-message","version":3,"message_id":"second","body":{"encoding":"base64","data":"AP8="},"application_properties":[{"name":"enabled","value":{"type":"bool","value":true}}]}"#, "\n",
        r#"{"format":"sift-message","version":1,"message_id":"third","body":{"encoding":"utf8","data":"third"}}"#
    ).as_bytes()));
    ui.app.send_dialog = Some(dialog);
    ui.idle();
    ui.button("Review batch send…");
    assert!(
        ui.node(Role::Label, "Send 3 imported messages to queue 'orders'?")
            .is_some()
    );
    assert!(ui.node(Role::Label, EAST_TARGET).is_some());
    assert!(ui.node(Role::Button, "Send batch").unwrap().is_disabled());
    ui.assert_no_commands();
    ui.button("Cancel");
    ui.assert_no_commands();
    ui.button("Review batch send…");
    ui.type_confirmation(QUEUE, QUEUE);
    ui.button("Send batch");
    let Command::SendImportedBatch {
        op,
        route,
        target: actual_target,
        batch,
        ..
    } = ui.one_command()
    else {
        panic!("expected confirmed batch");
    };
    assert_eq!(route.ns, FIRST);
    assert_eq!(route.generation, ui.app.connections[0].generation);
    assert_eq!(actual_target, target);
    assert_eq!(batch.items()[0].message.payload(), "雪\ncafé".as_bytes());
    assert_eq!(batch.items()[1].message.payload(), [0, 255]);
    assert_eq!(
        batch.items()[1].message.application_properties,
        [("enabled".into(), PropertyValue::Bool(true))]
    );
    ui.button("Stop after current transfer");
    assert!(matches!(ui.one_command(), Command::CancelOp(id) if id == op));
    ui.events
        .send(Event::BatchSendFinished {
            op,
            ns: route.ns,
            target,
            report: BatchSendReport {
                sent: 1,
                unknown: 1,
                not_sent: 1,
                detail: Some("Lost acknowledgment.".into()),
            },
        })
        .unwrap();
    ui.idle();
    for label in [
        "Sent: 1 · Not sent: 1 · Unknown: 1",
        "Sent: file messages 1–1",
        "Unknown: file messages 2–2",
        "Not sent: file messages 3–3",
    ] {
        assert!(ui.node(Role::Label, label).is_some(), "{label}");
    }
    ui.button("Close report");
    assert!(
        ui.app.send_dialog.is_none(),
        "uncertain file cannot be sent again from the old draft"
    );
    ui.assert_no_commands();
}

#[test]
fn scoped_session_probe_requires_a_session_id_on_every_imported_row() {
    let mut ui = Desktop::new();
    let mut profile = NamespaceProfile::new_connection_string("scoped batch".into());
    profile.id = FIRST;
    ui.app
        .start_connect(profile, SecretString::from("offline fixture"));
    let Command::Connect { req, .. } = ui.one_command() else {
        panic!("expected scoped connection");
    };
    let target = EntityPath::Queue(QUEUE.into());
    ui.events
        .send(Event::ConnectedEntity {
            req,
            ns: FIRST,
            host: "offline-fixture".into(),
            entity: target.clone(),
            session_id: None,
            requires_session: true,
        })
        .unwrap();
    ui.idle();
    let mut dialog = SendDialog::new(FIRST, target);
    dialog.load_batch(
        "session-batch.jsonl".into(),
        ImportedBatch::parse(concat!(
            r#"{"format":"sift-message","version":1,"session_id":"session-one","body":{"encoding":"utf8","data":"first"}}"#,
            "\n",
            r#"{"format":"sift-message","version":1,"body":{"encoding":"utf8","data":"second"}}"#,
        ).as_bytes()),
    );
    ui.app.send_dialog = Some(dialog);
    ui.idle();
    ui.button("Review batch send…");
    ui.button("Send batch");
    assert!(
        ui.app
            .send_dialog
            .as_ref()
            .unwrap()
            .error
            .as_deref()
            .unwrap()
            .contains("requires a session ID")
    );
    ui.assert_no_commands();
}

#[test]
fn a_rejected_file_does_not_leave_an_older_batch_armed() {
    let mut ui = Desktop::new();
    let mut dialog = SendDialog::new(FIRST, EntityPath::Queue(QUEUE.into()));
    dialog.load_batch(
        "good.jsonl".into(),
        ImportedBatch::parse(
            br#"{"format":"sift-message","version":1,"body":{"encoding":"utf8","data":"old"}}"#,
        ),
    );
    dialog.load_batch("bad.jsonl".into(), ImportedBatch::parse(b"\n{bad}"));
    ui.app.send_dialog = Some(dialog);
    ui.idle();
    assert!(
        ui.node(Role::Button, "Review batch send…")
            .unwrap()
            .is_disabled()
    );
    assert!(
        ui.nodes
            .iter()
            .any(|node| control_text(node).is_some_and(|text| text.starts_with("Line 2:")))
    );
    ui.assert_no_commands();
}
