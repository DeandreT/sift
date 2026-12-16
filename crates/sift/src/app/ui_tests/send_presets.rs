use super::*;
use sift_core::config::ProfileEnvironment::{Dev, Prod};
use sift_core::send_preset::Preset;

const TARGET: &str = "dispatch.events";
const INPUT: &[u8] = b" {\"kind\":\"sample\"}\r\n";

fn desktop() -> Desktop {
    let mut desktop = Desktop::new();
    desktop.app.connections[0].environment = Some(Prod);
    let mut draft = SendDialog::new(FIRST, EntityPath::Queue(QUEUE.into()));
    let json = r#"{
        "version":1,"alias":"sample","environment":"prod",
        "profile_id":"00000000-0000-0000-0000-000000000001",
        "destination":{"topic":"dispatch.events"},"fields":[
            {"key":"correlation_id","source":"uuid"},
            {"key":"app.request","source":"uuid"}
        ]
    }"#;
    draft.select_preset(Preset::read(json.as_bytes()));
    draft.sync_profile(desktop.app.connections.first());
    draft.open_payload_file(Some("example.json"), INPUT.to_vec());
    desktop.app.send_dialog = Some(draft);
    desktop.idle();
    desktop.assert_no_commands();
    desktop
}

#[test]
fn confirmed_review_sends_the_displayed_id_and_exact_bytes_to_the_alias_target() {
    let mut ui = desktop();
    ui.type_confirmation(TARGET, TARGET);
    let id = ui
        .nodes
        .iter()
        .filter_map(control_text)
        .filter_map(|text| text.strip_prefix("String: \"")?.strip_suffix('"'))
        .find(|id| Uuid::parse_str(id).is_ok())
        .expect("reviewed UUID")
        .to_owned();
    ui.assert_no_commands();
    ui.button("Send reviewed message");
    let Command::SendMessages {
        ns,
        target,
        messages,
        ..
    } = ui.one_command()
    else {
        panic!("expected send");
    };
    assert_eq!(ns, FIRST);
    assert_eq!(target, EntityPath::Topic(TARGET.into()));
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].payload(), INPUT);
    assert_eq!(messages[0].correlation_id.as_ref(), Some(&id));
    assert_eq!(messages[0].application_properties[0].1.text(), id);
}

#[test]
fn changed_generation_or_environment_revokes_even_a_typed_confirmation() {
    for environment_changed in [false, true] {
        let mut ui = desktop();
        ui.type_confirmation(TARGET, TARGET);
        if environment_changed {
            ui.app.connections[0].environment = Some(Dev);
        } else {
            ui.app.connections[0].generation = RequestId(5);
        }
        let draft = ui.app.send_dialog.take().expect("draft");
        ui.app.send_dialog = Some(ui.app.submit_send_dialog(draft));
        ui.idle();
        ui.assert_no_commands();
        assert!(ui.node(Role::Button, "Send reviewed message").is_none());
        ui.button("Review resolved values");
        ui.assert_no_commands();
        let confirm = ui.node(Role::Button, "Send reviewed message");
        if environment_changed {
            assert!(confirm.is_none());
        } else {
            assert!(confirm.expect("new review").is_disabled());
        }
    }
}
