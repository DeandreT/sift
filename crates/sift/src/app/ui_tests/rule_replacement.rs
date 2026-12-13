use sift_backend::bridge::ManagementFailure;
use sift_mgmt::{RuleFilter, RuleInfo, RuleProperties};

use super::*;

// The modal recenters after its grids have measured both definition columns.
// Wait for stable screen coordinates before sending real pointer input.
fn settle_editor(ui: &mut Desktop) {
    ui.idle();
    ui.idle();
    assert!(
        ui.app.edit_dialog.is_some(),
        "rule editor closed unexpectedly"
    );
}

fn scroll_preview_to_end(ui: &mut Desktop) {
    ui.frame(vec![
        InputEvent::PointerMoved(egui::pos2(640.0, 390.0)),
        InputEvent::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, -800.0),
            phase: egui::TouchPhase::Move,
            modifiers: Modifiers::NONE,
        },
    ]);
    settle_editor(ui);
}

fn original_rule() -> RuleInfo {
    RuleInfo {
        properties: RuleProperties {
            topic: "order-events".into(),
            subscription: "notifications".into(),
            name: "schema-gate".into(),
            filter: RuleFilter::True,
            action: Some("SET reviewed = true".into()),
        },
        created_at: None,
    }
}

#[test]
fn rule_editor_previews_without_writing_and_retains_draft_on_replacement_failure() {
    const DRAFT: &str = "sys.Label IS NOT NULL";
    let original = original_rule();
    let path = EntityInfo::Rule(original.clone()).path();
    for (failure, label) in [
        (ManagementFailure::RuleRestored, "Original restored"),
        (ManagementFailure::Uncertain, "Recovery required"),
    ] {
        let mut ui = Desktop::new();
        ui.app.run_action(AppAction::OpenEditDialog {
            ns: FIRST,
            info: Box::new(EntityInfo::Rule(original.clone())),
        });
        let EntityDescription::Rule(draft) = &mut ui
            .app
            .edit_dialog
            .as_mut()
            .expect("opened rule editor")
            .description
        else {
            panic!("expected a rule draft");
        };
        draft.filter = RuleFilter::Sql {
            expression: DRAFT.into(),
        };
        settle_editor(&mut ui);
        ui.button("Dry run filter");
        scroll_preview_to_end(&mut ui);
        ui.button("Run both filters");
        scroll_preview_to_end(&mut ui);
        assert!(ui.node(Role::Label, "Saved filter: Match").is_some());
        assert!(ui.node(Role::Label, "Draft filter: No match").is_some());
        ui.assert_no_commands();

        ui.click(Role::CheckBox, "I reviewed this non-atomic replacement");
        ui.button("Replace this rule");
        let Command::ReplaceReviewedRule {
            req,
            ns,
            original: reviewed,
            draft,
        } = ui.one_command()
        else {
            panic!("expected a reviewed rule replacement command");
        };
        assert_eq!(ns, FIRST);
        assert_eq!(*reviewed, original);
        assert_eq!(draft.action, original.properties.action);
        ui.events
            .send(Event::Mutated {
                req,
                ns,
                op: MutationOp::Updated,
                path: path.clone(),
                result: Err(sift_backend::BackendError {
                    management_failure: Some(failure),
                    ..sift_backend::BackendError::new("synthetic replacement rejection")
                }),
            })
            .expect("send rule replacement response");
        settle_editor(&mut ui);
        assert!(ui.node(Role::Label, label).is_some());
        assert!(matches!(
            &ui.app.edit_dialog.as_ref().expect("draft retained").description,
            EntityDescription::Rule(rule) if rule.filter == draft.filter
        ));
        assert!(
            ui.node(Role::CheckBox, "I reviewed this non-atomic replacement")
                .expect("confirmation control")
                .is_disabled()
        );
        ui.assert_no_commands();
        refresh_and_check_draft(&mut ui, &path, &original, &draft, failure);
    }
}

fn refresh_and_check_draft(
    ui: &mut Desktop,
    path: &EntityPath,
    original: &RuleInfo,
    draft: &RuleProperties,
    failure: ManagementFailure,
) {
    ui.button("Refresh rules");
    let Command::GetEntity {
        req,
        ns: FIRST,
        path: refreshed,
    } = ui.commands.try_recv().expect("refresh the editor")
    else {
        panic!("expected a read-only refresh");
    };
    assert_eq!(&refreshed, path);
    assert!(matches!(
        ui.one_command(),
        Command::ListRules { ns: FIRST, topic, subscription, .. }
            if topic == original.properties.topic && subscription == original.properties.subscription
    ));
    let mut current = original.clone();
    current.properties.action = Some("SET reviewed = false".into());
    ui.events
        .send(Event::Entity {
            req,
            ns: FIRST,
            path: refreshed,
            result: Ok(EntityInfo::Rule(current.clone())),
        })
        .expect("send fresh saved rule");
    ui.idle();
    let dialog = ui.app.edit_dialog.as_ref().expect("draft retained");
    assert_eq!(dialog.saved_rule(), Some(&current));
    assert_eq!(
        ui.node(Role::Button, "Copy original definition").is_some(),
        failure == ManagementFailure::Uncertain
    );
    assert!(matches!(
        &dialog.description,
        EntityDescription::Rule(rule) if rule == draft
    ));
    if failure == ManagementFailure::Uncertain {
        ui.button("Copy original definition");
        let [egui::OutputCommand::CopyText(copied)] = ui.output_commands.as_slice() else {
            panic!("expected the captured original");
        };
        assert_eq!(
            serde_json::from_str::<RuleProperties>(copied).expect("rule definition"),
            original.properties
        );
    }
    assert!(
        ui.node(Role::Button, "Replace this rule")
            .expect("replacement control")
            .is_disabled()
    );
    ui.assert_no_commands();
}

#[test]
fn rule_editor_retains_the_draft_but_cannot_apply_it_after_connection_changes() {
    let mut ui = Desktop::new();
    let original = original_rule();
    ui.app.run_action(AppAction::OpenEditDialog {
        ns: FIRST,
        info: Box::new(EntityInfo::Rule(original.clone())),
    });
    let dialog = ui.app.edit_dialog.as_mut().expect("opened rule editor");
    let EntityDescription::Rule(draft) = &mut dialog.description else {
        panic!("expected a rule draft");
    };
    draft.filter = RuleFilter::False;
    settle_editor(&mut ui);
    ui.click(Role::CheckBox, "I reviewed this non-atomic replacement");
    assert!(
        ui.app
            .edit_dialog
            .as_ref()
            .expect("reviewed draft")
            .confirm_rule_replacement
    );

    ui.app.invalidate_connection_mutation_targets(FIRST);
    settle_editor(&mut ui);

    for action in ["Replace this rule", "Refresh rules"] {
        assert!(ui.node(Role::Button, action).expect(action).is_disabled());
    }
    let dialog = ui.app.edit_dialog.as_ref().expect("draft retained");
    assert_eq!(dialog.saved_rule(), Some(&original));
    assert!(matches!(
        &dialog.description,
        EntityDescription::Rule(draft) if draft.filter == RuleFilter::False
    ));
    ui.assert_no_commands();
}
