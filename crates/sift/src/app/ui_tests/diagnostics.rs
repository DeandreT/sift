use super::*;

const PRIVATE_LOG: &str = "Endpoint=sb://sentinel.invalid;SharedAccessKey=sentinel_key \
    Authorization: Bearer sentinel_token message=sentinel_msg session=sentinel_session \
    entity=sentinel_queue HTTP-body=sentinel_http AMQP-body=sentinel_amqp \
    config=/tmp/sentinel_config.toml property=sentinel_property";

const MANAGEMENT_ERROR: &str = "Management permission denied for sentinel_queue";

fn seed_private_diagnostics(desktop: &mut Desktop) {
    desktop
        .app
        .log
        .with_test_subscriber(|| tracing::error!("{PRIVATE_LOG}"));
    let mut profile = NamespaceProfile::new_connection_string("sentinel_profile".to_owned());
    profile.transport = sift_core::connection::TransportType::AmqpWebSockets;
    desktop.app.log.observe_connection_mode(&profile);
    desktop
        .events
        .send(Event::Queues {
            req: RequestId(99),
            ns: FIRST,
            result: Err(sift_backend::BackendError {
                message: MANAGEMENT_ERROR.to_owned(),
                management_failure: None,
                detail: Some("Raw response: sentinel_permission_http_payload".to_owned()),
            }),
        })
        .unwrap();
    for req in 0..30 {
        desktop
            .events
            .send(Event::Sent {
                req: RequestId(100 + req),
                ns: FIRST,
                target: EntityPath::Queue("sentinel_queue".to_owned()),
                count: 1,
                result: Err(sift_backend::BackendError {
                    message: "sentinel_identifier_in_error".to_owned(),
                    management_failure: None,
                    detail: Some(PRIVATE_LOG.to_owned()),
                }),
            })
            .unwrap();
    }
    desktop.idle();
    desktop.time += 5.0; // Show the historical log entry after its toast expires.
    desktop.idle();
}

fn assert_local_entry_is_visible(desktop: &Desktop) {
    let labels: Vec<_> = desktop
        .nodes
        .iter()
        .filter(|node| node.role() == Role::Label)
        .filter_map(control_text)
        .collect();
    assert!(
        labels.contains(&"Log entry details") && labels.contains(&PRIVATE_LOG),
        "expected the selected log entry's details; rendered: {labels:?}",
    );
}

#[test]
fn reviewed_diagnostics_copy_the_visible_allowlisted_snapshot() {
    let mut desktop = Desktop::new();
    seed_private_diagnostics(&mut desktop);
    desktop.type_confirmation("Search logs", "Management permission denied");
    desktop.button("Entity read failed");
    assert!(desktop.node(Role::Label, MANAGEMENT_ERROR).is_some());
    assert!(
        desktop
            .node(
                Role::Label,
                "Raw response: sentinel_permission_http_payload"
            )
            .is_none()
    );
    desktop.button("Close");

    desktop.type_confirmation("Search logs", "SENTINEL_SESSION");
    desktop.click(Role::ComboBox, "All levels");
    desktop.button("WARN");
    assert!(desktop.node(Role::Button, PRIVATE_LOG).is_none());
    desktop.click(Role::ComboBox, "WARN");
    desktop.button("ERROR");
    desktop.button(PRIVATE_LOG);
    assert_local_entry_is_visible(&desktop);
    desktop.button("Review shareable report");
    assert!(
        desktop
            .node(Role::Label, &desktop.app.log.diagnostic_report())
            .is_some()
    );
    desktop.button("Cancel");
    assert_local_entry_is_visible(&desktop);
    assert!(desktop.node(Role::ComboBox, "ERROR").is_some());
    assert_eq!(desktop.output_commands, []);
    desktop.button("Close");
    assert_eq!(
        desktop
            .node(Role::TextInput, "Search logs")
            .unwrap()
            .value(),
        Some("SENTINEL_SESSION"),
    );
    desktop.type_confirmation("Search logs", "message send failed");

    let reviewed = desktop.app.log.diagnostic_report();
    desktop.button("Review diagnostics");
    assert!(desktop.node(Role::Label, &reviewed).is_some());
    assert_eq!(desktop.output_commands, []);
    desktop
        .app
        .log
        .record_error(ErrorCategory::Configuration, Some("sentinel_config_path"));
    desktop.idle();
    assert_ne!(reviewed, desktop.app.log.diagnostic_report());
    assert!(desktop.node(Role::Label, &reviewed).is_some());
    desktop.button("Copy Diagnostics");

    let [egui::OutputCommand::CopyText(text)] = desktop.output_commands.as_slice() else {
        panic!("the Copy Diagnostics action must emit exactly one text clipboard command");
    };
    assert_eq!(text, &reviewed);
    assert!(text.len() < 2048);
    assert!(!text.contains("sentinel"));
    let mut lines = text.lines();
    assert_eq!(
        lines.next().unwrap(),
        concat!("Sift version: ", env!("CARGO_PKG_VERSION"))
    );
    assert_eq!(
        lines.next().unwrap(),
        format!(
            "Platform: {} ({})",
            std::env::consts::OS,
            std::env::consts::ARCH
        )
    );
    assert_eq!(
        lines.next(),
        Some("Transport / authentication attempted this run:")
    );
    assert_eq!(lines.next(), Some("  AMQP WebSockets / SAS"));
    assert_eq!(lines.next(), Some("Recent error categories (UTC):"));
    let errors: Vec<_> = lines.collect();
    assert_eq!(errors.len(), 24);
    for entry in errors {
        let (timestamp, category) = entry.trim().split_once("  ").unwrap();
        assert!(
            time::OffsetDateTime::parse(timestamp, &time::format_description::well_known::Rfc3339)
                .is_ok()
        );
        assert_eq!(category, "Message send failed");
    }
}

#[test]
fn keyboard_pages_the_report_before_escape_returns_to_local_details() {
    let mut desktop = Desktop::new();
    desktop.screen_size = egui::vec2(900.0, 600.0);
    seed_private_diagnostics(&mut desktop);
    desktop.type_confirmation("Search logs", "SENTINEL_SESSION");
    desktop.button(PRIVATE_LOG);
    assert_local_entry_is_visible(&desktop);
    desktop.button("Review shareable report");

    let report = desktop.app.log.diagnostic_report();
    let label_top = |desktop: &Desktop| {
        desktop
            .node(Role::Label, &report)
            .expect("exact report, independent of the one matching log entry")
            .bounds()
            .expect("report label bounds")
            .y0
    };
    let top = label_top(&desktop);
    key(&mut desktop, Key::PageDown);
    assert!(
        label_top(&desktop) < top - 10.0,
        "Page Down must scroll the report"
    );
    key(&mut desktop, Key::PageUp);
    assert!(
        (label_top(&desktop) - top).abs() < 1.0,
        "Page Up must return to the first rows"
    );
    key(&mut desktop, Key::Escape);
    assert_local_entry_is_visible(&desktop);
    assert_eq!(desktop.output_commands, []);
}
