use super::*;
use sift_backend::BatchSendReport;
use sift_core::message::PropertyValue;
use sift_core::message_batch::BatchPreflight;

#[test]
fn production_batch_reviews_target_and_count_and_never_retries_unknown_outcome() {
    let mut ui = Desktop::new();
    ui.app.connections[0].environment = Some(ProfileEnvironment::Prod);
    ui.app.config.ui.confirm_delete_typed_name = false;
    let target = EntityPath::Queue(QUEUE.into());
    let mut dialog = SendDialog::new(FIRST, target.clone());
    dialog.load_batch("fixture.jsonl".into(), BatchPreflight::inspect("fixture.jsonl", concat!(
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
        BatchPreflight::inspect("session-batch.jsonl", concat!(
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
        BatchPreflight::inspect(
            "good.jsonl",
            br#"{"format":"sift-message","version":1,"body":{"encoding":"utf8","data":"old"}}"#,
        ),
    );
    dialog.load_batch(
        "bad.jsonl".into(),
        BatchPreflight::inspect("bad.jsonl", b"\n{bad}"),
    );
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

#[test]
fn batch_file_preflight_can_be_corrected_and_cancelled_without_touching_a_parked_draft() {
    let mut ui = Desktop::new();
    ui.app.connections[1].environment = Some(ProfileEnvironment::Prod);
    let target = EntityPath::Queue(QUEUE.into());
    let mut dialog = SendDialog::new(FIRST, target.clone());
    dialog.body = "draft body".into();
    dialog.subject = "draft.subject".into();
    dialog.properties = vec![("attempt".into(), PropertyValue::String("3".into())).into()];
    ui.app.send_dialog = Some(dialog);
    ui.idle();
    ui.button("Set draft aside");

    ui.app.run_action(AppAction::OpenSendDialog {
        ns: SECOND,
        target: target.clone(),
        prefill: None,
    });
    ui.idle();

    let files = tempfile::tempdir().unwrap();
    let [spreadsheet, invalid, corrected] = batch_files(files.path());

    choose_fixture(&mut ui, "Open batch…", spreadsheet);
    assert!(ui.node(Role::Label, "Batch blocked").is_some());
    choose_fixture(&mut ui, "Open corrected file…", invalid);
    assert!(ui.nodes.iter().any(|node| {
        control_text(node).is_some_and(|text| {
            text.starts_with(r#"Line 2: Custom property "attempt": Expected Int, found String."#)
        })
    }));
    assert!(
        ui.node(Role::Button, "Review batch send…")
            .unwrap()
            .is_disabled()
    );
    ui.assert_no_commands();

    choose_fixture(&mut ui, "Open corrected file…", corrected);
    assert!(ui.node(Role::Label, "7 valid · 0 sent").is_some());
    let sixth = "Line 6: preflight-06 · 4 bytes";
    let role = ui
        .nodes
        .iter()
        .find(|node| control_text(node) == Some(sixth))
        .expect("the sixth record is available for inspection")
        .role();
    ui.click(role, sixth);
    for detail in [
        "Body · Binary · 4 bytes",
        "TTL (s): 180.125",
        "attempt · Int · 3",
        r#"attempt-text · String · "3""#,
    ] {
        assert!(ui.node(Role::Label, detail).is_some(), "{detail}");
    }
    let batch = ui
        .app
        .send_dialog
        .as_ref()
        .unwrap()
        .reviewable_batch()
        .unwrap();
    let message = &batch.items()[5].message;
    assert_eq!(message.payload(), [0, 255, 76, 200]);
    assert_eq!(
        message.time_to_live,
        Some(std::time::Duration::from_millis(180_125))
    );
    assert_eq!(
        message.application_properties,
        [
            ("attempt".into(), PropertyValue::Int(3)),
            ("attempt-text".into(), PropertyValue::String("3".into())),
            ("untouched".into(), PropertyValue::Bool(true)),
        ]
    );
    ui.button("Review batch send…");
    assert!(ui.node(Role::Label, WEST_TARGET).is_some());
    assert!(ui.node(Role::Button, "Send batch").unwrap().is_disabled());
    ui.button("Cancel");
    ui.button("Reopen send draft");
    let draft = ui.app.send_dialog.as_mut().unwrap();
    assert_eq!((draft.ns, &draft.target), (FIRST, &target));
    let draft = draft.build_message().unwrap();
    assert_eq!(
        (draft.body.as_str(), draft.subject.as_deref()),
        ("draft body", Some("draft.subject"))
    );
    assert_eq!(
        draft.application_properties,
        [("attempt".into(), PropertyValue::String("3".into()))]
    );
    ui.assert_no_commands();
}

fn batch_files(directory: &std::path::Path) -> [PathBuf; 3] {
    const CORRECTED: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../core/src/message_batch/fixtures/preflight.jsonl"
    ));
    let spreadsheet = directory.join("export.csv");
    let invalid = directory.join("preflight.jsonl");
    let corrected = directory.join("preflight-fixed.jsonl");
    let invalid_contents = CORRECTED.replacen(
        r#""type":"int","value":3"#,
        r#""type":"int","value":"3""#,
        1,
    );
    std::fs::write(&spreadsheet, b"source,message\norders,synthetic").unwrap();
    std::fs::write(&invalid, invalid_contents).unwrap();
    std::fs::write(&corrected, CORRECTED).unwrap();
    [spreadsheet, invalid, corrected]
}

fn choose_fixture(ui: &mut Desktop, label: &str, path: PathBuf) {
    let CommandPort::Fixture(fixture) = &ui.app.backend else {
        panic!("expected fixture command port");
    };
    fixture.import_file.set(Some(path));
    ui.button(label);
    ui.app.finish_fixture_batch_file();
    // Let the modal finish recentering after replacing the blocked file view
    // with the larger record review, before measuring a click target.
    ui.idle();
    ui.idle();
    ui.idle();
}
