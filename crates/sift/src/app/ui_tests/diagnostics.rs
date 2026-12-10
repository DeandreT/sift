use super::*;

const PRIVATE_LOG: &str = "Endpoint=sb://sentinel.invalid;SharedAccessKey=sentinel_key \
    Authorization: Bearer sentinel_token message=sentinel_msg session=sentinel_session \
    entity=sentinel_queue HTTP-body=sentinel_http AMQP-body=sentinel_amqp \
    config=/tmp/sentinel_config.toml property=sentinel_property";

#[test]
fn reviewed_diagnostics_copy_the_visible_allowlisted_snapshot() {
    let mut desktop = Desktop::new();
    desktop
        .app
        .log
        .with_test_subscriber(|| tracing::error!("{PRIVATE_LOG}"));
    let mut profile = NamespaceProfile::new_connection_string("sentinel_profile".to_owned());
    profile.transport = sift_core::connection::TransportType::AmqpWebSockets;
    desktop.app.log.observe_connection_mode(&profile);
    let management_error = "Management permission denied for sentinel_queue";
    desktop
        .events
        .send(Event::Queues {
            req: RequestId(99),
            ns: FIRST,
            result: Err(sift_backend::BackendError {
                message: management_error.to_owned(),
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
                    detail: Some(PRIVATE_LOG.to_owned()),
                }),
            })
            .unwrap();
    }
    desktop.idle();
    desktop.time += 5.0; // Show the historical log entry after its toast expires.
    desktop.idle();
    desktop.type_confirmation("Search logs", "Management permission denied");
    desktop.button("Entity read failed");
    assert!(desktop.node(Role::Label, management_error).is_some());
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
    desktop.button("Review shareable report");
    desktop.button("Cancel");
    assert!(desktop.app.log_panel.has_dialog());
    assert!(desktop.node(Role::Label, PRIVATE_LOG).is_some());
    assert!(desktop.output_commands.is_empty());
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
    assert!(desktop.output_commands.is_empty());
    desktop.app.log.record_error(
        crate::diagnostics::ErrorCategory::Configuration,
        Some("sentinel_config_path"),
    );
    desktop.idle();
    assert_ne!(reviewed, desktop.app.log.diagnostic_report());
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
