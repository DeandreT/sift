use super::*;
use sift_core::config::{NamespaceProfile, ProfileEnvironment};

const SEND: &str = "Send reviewed job and save receipts…";
const BACK: &str = "Back to settings";
const INDEPENDENT: &str = "Send valid rows even if other rows are rejected";

fn production_review(rejected: bool) -> (tempfile::TempDir, Desktop) {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("job");
    let mut sample = include_str!("../../../../../docs/examples/advanced-bulk.jsonl")
        .replace("-4000-8000-", "-0000-0000-")
        .replace("staging", "prod");
    if rejected {
        sample = format!("{}\n{{}}\n", sample.trim_end());
    }
    std::fs::write(&path, sample).expect("job");
    let mut desktop = Desktop::new();
    let mut profile = NamespaceProfile::new_connection_string("East".into());
    profile.id = FIRST;
    profile.environment = Some(ProfileEnvironment::Prod);
    desktop.app.connections[0].environment = profile.environment;
    desktop.app.config.profiles.push(profile);
    desktop.app.open_bulk(FIRST);
    let dialog = desktop.app.bulk.as_mut().expect("dialog");
    dialog.manifest_selection = Some(path);
    dialog.receipt_selection = Some(dir.path().join("receipts"));
    settle(&mut desktop);
    desktop.button("Select JSONL manifest…");
    review(&mut desktop);
    (dir, desktop)
}

fn wait_for(desktop: &mut Desktop, role: Role, text: &str) {
    let start = std::time::Instant::now();
    while desktop.node(role, text).is_none() {
        assert!(start.elapsed().as_secs() < 5, "waiting for {text}");
        std::thread::yield_now();
        desktop.idle();
    }
    settle(desktop);
}

// The modal recenters when the background worker swaps settings, review and status.
// Let the scroll areas measure their new contents before using pointer coordinates.
fn settle(desktop: &mut Desktop) {
    desktop.idle();
    desktop.idle();
    desktop.idle();
}

fn review(desktop: &mut Desktop) {
    settle(desktop);
    desktop.button("Review bulk job");
    wait_for(desktop, Role::Button, SEND);
    assert!(desktop.nodes.iter().any(|node| {
        node.value()
            .is_some_and(|value| value.starts_with("Review expires at ") && value.ends_with(" UTC"))
    }));
    assert!(
        desktop
            .node(Role::Button, SEND)
            .expect("send button")
            .is_disabled()
    );
    desktop.assert_no_commands();
}

// Focus the actual destination editor by its stable widget ID. The modal's
// scroll offset can change between measuring and clicking a text field.
fn enter(desktop: &mut Desktop, target: &str, text: &str) {
    let id = egui::Id::new(("bulk-confirm", target));
    desktop.ctx.memory_mut(|memory| memory.request_focus(id));
    desktop.idle();
    assert!(desktop.ctx.memory(|memory| memory.has_focus(id)));
    let select = |pressed| InputEvent::Key {
        key: Key::A,
        physical_key: Some(Key::A),
        pressed,
        repeat: false,
        modifiers: Modifiers::COMMAND,
    };
    desktop.frame(vec![
        select(true),
        select(false),
        InputEvent::Text(text.into()),
    ]);
    desktop.idle();
    let input = desktop.node(Role::TextInput, target).expect("confirmation");
    assert_eq!(input.value(), Some(text));
}

fn confirm(desktop: &mut Desktop) {
    enter(desktop, "queue:orders", "orders");
    assert!(
        desktop
            .node(Role::Button, SEND)
            .expect("send button")
            .is_disabled()
    );
    enter(desktop, "topic:sample.events", "topic:sample.events");
    assert!(
        desktop
            .node(Role::Button, SEND)
            .expect("send button")
            .is_disabled()
    );
    enter(desktop, "topic:sample.events", "sample.events");
    desktop.assert_no_commands();
}

#[test]
fn blocked_production_job_requires_fresh_confirmation_after_changing_settings() {
    let (dir, mut desktop) = production_review(true);
    confirm(&mut desktop);
    assert!(
        desktop
            .node(Role::Button, SEND)
            .expect("send button")
            .is_disabled()
    );
    desktop.button(BACK);
    settle(&mut desktop);
    desktop.click(Role::CheckBox, INDEPENDENT);
    review(&mut desktop);
    confirm(&mut desktop);
    assert!(
        !desktop
            .node(Role::Button, SEND)
            .expect("send button")
            .is_disabled()
    );
    assert!(!dir.path().join("receipts").exists());
    desktop.button(SEND);
    wait_for(
        &mut desktop,
        Role::Label,
        "Stopping cannot recall an in-flight message. Check unknown receipts.",
    );
    assert!(dir.path().join("receipts").is_file());
    let command = desktop.one_command();
    assert!(matches!(command, Command::AdvancedBulk(_)));
    assert!(desktop.node(Role::Button, "Close").is_none());
    desktop.button("Stop queued work");
    drop(command);
    settle(&mut desktop);
    assert!(
        desktop
            .node(
                Role::Label,
                "Worker stopped. Reconcile the receipt journal."
            )
            .is_some()
    );
    assert!(desktop.node(Role::Button, BACK).is_none());
    desktop.button("Close");
    assert!(desktop.app.bulk.is_none());
    desktop.assert_no_commands();
}

#[test]
fn existing_receipts_require_a_new_review_without_overwriting_the_file() {
    let (dir, mut desktop) = production_review(false);
    let path = dir.path().join("receipts");
    std::fs::write(&path, "existing").expect("existing file");
    confirm(&mut desktop);
    desktop.button(SEND);
    wait_for(&mut desktop, Role::Label, "Choose a new receipt file.");
    assert_eq!(std::fs::read_to_string(path).expect("receipts"), "existing");
    desktop.assert_no_commands();
    desktop.button(BACK);
    review(&mut desktop);
    desktop.button("Close");
    desktop.assert_no_commands();
}

#[test]
fn connection_changes_during_approval_block_production_dispatch() {
    for change in ["generation", "environment", "scope"] {
        let (_dir, mut desktop) = production_review(false);
        confirm(&mut desktop);
        // Release the real button without Desktop::click's extra idle frames:
        // change the connection before the next poll of the approval worker.
        let button = desktop.node(Role::Button, SEND).expect("send button");
        assert!(!button.is_disabled());
        let bounds = button.bounds().expect("button bounds");
        #[allow(clippy::cast_possible_truncation)]
        let pos = egui::pos2(
            f64::midpoint(bounds.x0, bounds.x1) as f32,
            f64::midpoint(bounds.y0, bounds.y1) as f32,
        );
        desktop.frame(vec![InputEvent::PointerMoved(pos)]);
        for pressed in [true, false] {
            desktop.frame(vec![InputEvent::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed,
                modifiers: Modifiers::NONE,
            }]);
        }
        let connection = &mut desktop.app.connections[0];
        match change {
            "generation" => connection.generation = RequestId(99),
            "environment" => connection.environment = Some(ProfileEnvironment::Staging),
            _ => connection.scope = Some(scoped_queue(FIRST).path),
        }
        wait_for(&mut desktop, Role::Label, "Stopped before submission.");
        desktop.assert_no_commands();
        assert!(desktop.node(Role::Button, BACK).is_none());
        desktop.button("Close");
        assert!(desktop.app.bulk.is_none());
    }
}
