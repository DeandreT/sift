use super::*;
use sift_backend::bulk::{Limits, review};
use sift_core::config::{NamespaceProfile, ProfileEnvironment};

#[test]
fn bulk_review_is_inert_and_reconnection_blocks_approved_dispatch() {
    for reconnect in [true, false] {
        let mut desktop = Desktop::new();
        let mut profile = NamespaceProfile::new_connection_string("East".into());
        profile.id = FIRST;
        profile.environment = Some(ProfileEnvironment::Staging);
        desktop.app.config.profiles.push(profile.clone());
        desktop.app.connections[0].environment = profile.environment;
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("job");
        let sample = include_str!("../../../../../docs/examples/advanced-bulk.jsonl");
        std::fs::write(&path, sample.replace("-4000-8000-", "-0000-0000-")).expect("job");
        let plan =
            review(&profile, &path, None, Limits::default(), None, || false).expect("review");
        desktop.app.open_bulk(FIRST);
        desktop
            .app
            .bulk
            .as_mut()
            .expect("dialog")
            .stage_fixture(plan);
        desktop.idle();
        desktop.assert_no_commands();
        let button = desktop.node(Role::Button, "Send reviewed job and save receipts…");
        assert!(button.expect("confirmation").is_disabled());
        desktop
            .app
            .bulk
            .as_mut()
            .expect("dialog")
            .approve_fixture(&dir.path().join("receipts"));
        if reconnect {
            desktop.app.connections[0].generation = RequestId(99);
        }
        desktop.idle();
        if reconnect {
            desktop.assert_no_commands();
        } else {
            assert!(matches!(desktop.one_command(), Command::AdvancedBulk(_)));
        }
    }
}
