//! Drive the desktop frame with egui input; the channel fixture stands in
//! for the broker, not for the controller or any of the widgets.

use std::cell::Cell;
use std::path::PathBuf;

use crossbeam_channel::{Receiver, Sender, unbounded};
use egui::accesskit::{Node, Role};
use egui::{Event as InputEvent, Key, Modifiers, PointerButton, Pos2};
use sift_backend::{Disposition, HeldDelivery, LockEntry, LockOutcome, LockReport, ReceiveMode};
use sift_core::message::{MessageState, SiftMessage};
use sift_core::secrets::EphemeralStore;
use sift_mgmt::{NamespaceInfo, QueueInfo, QueueProperties};
use uuid::Uuid;

use super::*;
use crate::icons::{Icon, icon};

mod advanced_bulk;
mod batch_messages;
mod command_palette;
mod connection_order;
mod connection_profiles;
mod dashboard_triage;
mod diagnostics;
mod environment;
mod freshness;
mod message_selection;
mod peek_history;
mod peeklocks;
mod queue_navigation;
mod replay;
mod rule_replacement;
mod send_presets;
mod sessions;
mod settings;
mod startup;
mod triage_views;
mod typed_properties;

const FIRST: NamespaceId = Uuid::from_u128(1);
const SECOND: NamespaceId = Uuid::from_u128(2);
const QUEUE: &str = "orders";
const EAST_TARGET: &str = "Namespace: East (orders-east)";
const WEST_TARGET: &str = "Namespace: West (orders-west)";

#[test]
fn uncertain_send_keeps_draft_without_retrying() {
    let mut desktop = Desktop::new();
    let target = EntityPath::Queue(QUEUE.into());
    let mut dialog = SendDialog::new(FIRST, target.clone());
    dialog.body = "keep my draft".into();
    dialog.repeat = 2;
    dialog.schedule_in_minutes = "5".into();
    desktop.app.send_dialog = Some(dialog);
    desktop.idle();
    let send_label = format!("{} Send", icon(Icon::Send));
    for failure in [
        "Delivery not confirmed. Synthetic operation error.",
        "Delivery not confirmed. The background operation stopped unexpectedly.",
    ] {
        desktop.click(Role::Button, &send_label);
        let req = desktop.app.pending_send.expect("send pending");
        assert!(
            matches!(desktop.one_command(), Command::ScheduleMessages { req: sent, messages, .. } if sent == req && messages.len() == 2)
        );
        desktop
            .events
            .send(Event::Sent {
                req,
                ns: FIRST,
                target: target.clone(),
                count: 2,
                result: Err(sift_backend::BackendError::new(failure)),
            })
            .expect("post mock failure");
        desktop.idle();
        let draft = desktop.app.send_dialog.as_ref().expect("draft remains");
        assert_eq!(draft.body, "keep my draft");
        assert_eq!(draft.error.as_deref(), Some(failure));
        assert!(desktop.app.pending_send.is_none());
        desktop.assert_no_commands();
    }

    inspect_destination_and_reopen_draft(&mut desktop, &target);

    let disconnected = desktop.app.connections.remove(0);
    assert_eq!(disconnected.profile_id, FIRST);
    desktop.button(&send_label);
    assert!(desktop.app.pending_send.is_none());
    let draft = desktop
        .app
        .send_dialog
        .as_ref()
        .expect("disconnected draft");
    assert_eq!(draft.body, "keep my draft");
    assert!(
        draft
            .error
            .as_deref()
            .is_some_and(|error| error.contains("Reconnect"))
    );
    desktop.assert_no_commands();
    desktop.app.connections.insert(0, disconnected);
    desktop.idle();

    // An explicit action still works in the same UI after both terminal errors.
    desktop.click(Role::Button, &send_label);
    let req = desktop.app.pending_send.expect("new send pending");
    assert!(
        matches!(desktop.one_command(), Command::ScheduleMessages { req: sent, messages, .. } if sent == req && messages.len() == 2)
    );
    desktop
        .events
        .send(Event::Sent {
            req,
            ns: FIRST,
            target,
            count: 2,
            result: Ok(vec![100, 101]),
        })
        .expect("post mock success");
    desktop.idle();
    assert!(desktop.app.send_dialog.is_none());
    assert!(desktop.app.pending_send.is_none());
    assert!(matches!(
        desktop.one_command(),
        Command::GetEntity { ns: FIRST, .. }
    ));
}

fn inspect_destination_and_reopen_draft(desktop: &mut Desktop, target: &EntityPath) {
    desktop.button("Set draft aside");
    assert!(desktop.app.parked_send_draft.is_some());
    desktop.assert_no_commands();
    desktop.button(&format!("{} Refresh", icon(Icon::RefreshCw)));
    let Command::GetEntity { req, ns, path } = desktop.one_command() else {
        panic!("expected a destination inspection command");
    };
    assert_eq!((ns, &path), (FIRST, target));
    desktop
        .events
        .send(Event::Entity {
            req,
            ns,
            path,
            result: Ok(EntityInfo::Queue(QueueInfo {
                properties: QueueProperties {
                    name: QUEUE.into(),
                    ..QueueProperties::default()
                },
                runtime: sift_mgmt::EntityRuntimeInfo::default(),
            })),
        })
        .expect("post mock destination details");
    desktop.idle();
    desktop.button("Reopen send draft");
    assert!(desktop.app.parked_send_draft.is_none());
    let draft = desktop.app.send_dialog.as_ref().expect("original draft");
    assert_eq!(draft.body, "keep my draft");
    assert_eq!(draft.repeat, 2);
    assert_eq!(draft.schedule_in_minutes, "5");
    desktop.assert_no_commands();
}

pub(super) struct CommandFixture {
    commands: Sender<Command>,
    id: Cell<u64>,
    import_file: Cell<Option<PathBuf>>,
    config_path: Option<PathBuf>,
}

impl CommandFixture {
    pub(super) fn send(&self, command: Command) {
        self.commands.send(command).expect("command capture open");
    }

    pub(super) fn next_id(&self) -> u64 {
        let id = self.id.get();
        self.id.set(id + 1);
        id
    }

    pub(super) fn pick_import_file(&self) -> Option<PathBuf> {
        self.import_file.take()
    }

    pub(super) fn config_path(&self) -> Option<&std::path::Path> {
        self.config_path.as_deref()
    }
}

struct Desktop {
    // Close the event channel before SiftApp::drop waits for broker shutdown.
    events: Sender<Event>,
    app: SiftApp,
    commands: Receiver<Command>,
    ctx: egui::Context,
    screen_size: egui::Vec2,
    nodes: Vec<Node>,
    output_commands: Vec<egui::OutputCommand>,
    time: f64,
    system_theme: Option<egui::Theme>,
}

impl Desktop {
    fn new() -> Self {
        Self::with_options(AppConfig::default(), Box::<EphemeralStore>::default(), None)
    }

    fn with_options(
        config: AppConfig,
        secrets: Box<dyn SecretStore>,
        config_path: Option<PathBuf>,
    ) -> Self {
        let mut desktop = Self::disconnected(config, secrets, config_path);
        let app = &mut desktop.app;
        for (ns, name, service_name) in [
            (FIRST, "East", "orders-east"),
            (SECOND, "West", "orders-west"),
        ] {
            let mut queue = QueueInfo {
                properties: QueueProperties {
                    name: QUEUE.into(),
                    ..Default::default()
                },
                runtime: sift_mgmt::EntityRuntimeInfo::default(),
            };
            if ns == FIRST {
                queue.runtime.count_details.active = 2;
            } else {
                queue.runtime.count_details.dead_letter = 2;
            }
            app.connections.push(Connection {
                scope: None,
                scoped_session_required: false,
                profile_id: ns,
                name: name.into(),
                environment: None,
                generation: RequestId(0),
                info: Some(NamespaceInfo {
                    namespace_host: Some("sample.servicebus.windows.net".into()),
                    name: service_name.into(),
                    ..Default::default()
                }),
                tree: EntityTree {
                    queues: Loadable::Loaded(vec![queue.clone()]),
                    ..Default::default()
                },
            });
            app.tab_state(&scoped_queue(ns)).info = Loadable::Loaded(EntityInfo::Queue(queue));
        }
        // Start in a connected workspace, on the first namespace's queue.
        app.open_entity_tab(&scoped_queue(FIRST));
        desktop.idle();
        desktop
    }

    fn disconnected(
        config: AppConfig,
        secrets: Box<dyn SecretStore>,
        config_path: Option<PathBuf>,
    ) -> Self {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        crate::icons::install(&ctx);
        let (command_tx, commands) = unbounded();
        let (events, event_rx) = unbounded();
        let app = SiftApp::with_backend(
            CommandPort::Fixture(CommandFixture {
                commands: command_tx,
                id: Cell::new(1),
                import_file: Cell::default(),
                config_path,
            }),
            event_rx,
            config,
            secrets,
            LogBuffer::default(),
        );
        Self {
            events,
            app,
            commands,
            ctx,
            screen_size: egui::vec2(1280.0, 900.0),
            nodes: Vec::new(),
            output_commands: Vec::new(),
            time: 0.0,
            system_theme: None,
        }
    }

    fn frame(&mut self, events: Vec<InputEvent>) -> std::time::Duration {
        self.time += 0.1;
        let output = self.ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(Pos2::ZERO, self.screen_size)),
                time: Some(self.time),
                system_theme: self.system_theme,
                modifiers: events
                    .iter()
                    .find_map(|e| match e {
                        InputEvent::PointerButton { modifiers, .. }
                        | InputEvent::Key { modifiers, .. } => Some(*modifiers),
                        _ => None,
                    })
                    .unwrap_or_default(),
                events,
                ..Default::default()
            },
            |ui| {
                self.app.run_logic(ui.ctx());
                self.app.render_frame(ui);
            },
        );
        self.output_commands.extend(output.platform_output.commands);
        self.nodes = output
            .platform_output
            .accesskit_update
            .expect("accessibility tree")
            .nodes
            .into_iter()
            .map(|(_, node)| node)
            .collect();
        output.viewport_output[&egui::ViewportId::ROOT].repaint_delay
    }

    fn idle(&mut self) {
        // Give popups and freshly laid out controls a pass to settle before
        // using their bounds for the next real input event.
        self.frame(Vec::new());
        self.frame(Vec::new());
    }

    fn node(&self, role: Role, text: &str) -> Option<&Node> {
        let mut matches = self
            .nodes
            .iter()
            .filter(|node| node.role() == role && control_text(node) == Some(text));
        let result = matches.next();
        assert!(matches.next().is_none(), "ambiguous {role:?}: {text}");
        result
    }

    fn click(&mut self, role: Role, text: &str) {
        let bounds = self
            .node(role, text)
            .unwrap_or_else(|| {
                let visible: Vec<_> = self
                    .nodes
                    .iter()
                    .filter(|node| node.role() == role)
                    .filter_map(control_text)
                    .collect();
                panic!("missing {role:?}: {text}; rendered: {visible:?}")
            })
            .bounds()
            .expect("control bounds");
        #[allow(clippy::cast_possible_truncation)] // AccessKit widens egui coordinates to f64.
        let pos = egui::pos2(
            f64::midpoint(bounds.x0, bounds.x1) as f32,
            f64::midpoint(bounds.y0, bounds.y1) as f32,
        );
        self.click_at(pos);
    }

    fn click_at(&mut self, pos: Pos2) {
        self.pointer(pos, PointerButton::Primary, Modifiers::NONE);
    }

    fn row_click(&mut self, label: &str, button: PointerButton, modifiers: Modifiers) {
        let bounds = self.node(Role::Label, label).unwrap().bounds().unwrap();
        #[allow(clippy::cast_possible_truncation)]
        let pos = egui::pos2(
            f64::midpoint(bounds.x0, bounds.x1) as f32,
            f64::midpoint(bounds.y0, bounds.y1) as f32,
        );
        self.pointer(pos, button, modifiers);
    }

    fn pointer(&mut self, pos: Pos2, button: PointerButton, modifiers: Modifiers) {
        self.frame(vec![InputEvent::PointerMoved(pos)]);
        for pressed in [true, false] {
            self.frame(vec![InputEvent::PointerButton {
                pos,
                button,
                pressed,
                modifiers,
            }]);
        }
        self.idle();
    }

    fn button(&mut self, label: &str) {
        self.click(Role::Button, label);
    }

    fn type_name(&mut self, name: &str) {
        self.type_confirmation(QUEUE, name);
    }

    fn type_confirmation(&mut self, target: &str, name: &str) {
        self.click(Role::TextInput, target);
        let select_all = |pressed| InputEvent::Key {
            key: Key::A,
            physical_key: Some(Key::A),
            pressed,
            repeat: false,
            modifiers: Modifiers::COMMAND,
        };
        self.frame(vec![
            select_all(true),
            select_all(false),
            InputEvent::Text(name.into()),
        ]);
        self.idle();
        assert_eq!(
            self.node(Role::TextInput, target)
                .expect("typed name field")
                .value(),
            Some(name)
        );
    }

    fn assert_confirm_enabled(&self, enabled: bool) {
        let confirm = self.node(Role::Button, "Purge").expect("confirm button");
        assert_eq!(!confirm.is_disabled(), enabled);
    }

    fn assert_no_commands(&self) {
        let commands: Vec<_> = self.commands.try_iter().collect();
        assert!(commands.is_empty(), "unexpected commands: {commands:?}");
    }

    fn one_command(&self) -> Command {
        let command = self.commands.try_recv().expect("expected one command");
        self.assert_no_commands();
        command
    }

    fn assert_purge_command(&self, ns: NamespaceId, dead_letter: bool) {
        let command = self.one_command();
        let Command::StartPurge {
            ns: actual, source, ..
        } = command
        else {
            panic!("expected a purge command, got {command:?}");
        };
        assert_eq!(actual, ns);
        assert_eq!(source, message_source(dead_letter));
        assert!(self.node(Role::Button, "Purge").is_none());
    }
}

fn control_text(node: &Node) -> Option<&str> {
    match node.role() {
        Role::Label | Role::ComboBox | Role::SpinButton => node.value(),
        Role::TextInput | Role::MultilineTextInput => node.placeholder(),
        _ => node.label(),
    }
}

fn scoped_queue(ns: NamespaceId) -> ScopedEntity {
    ScopedEntity::new(ns, EntityPath::Queue(QUEUE.into()))
}

fn message_source(dead_letter: bool) -> MessageSource {
    let entity = EntityPath::Queue(QUEUE.into());
    if dead_letter {
        MessageSource::dead_letter(entity)
    } else {
        MessageSource::main(entity)
    }
}

#[test]
fn purge_requires_typed_confirmation_and_dispatches_only_to_the_chosen_source() {
    let mut ui = Desktop::new();
    let purge_toolbar = format!("{} Purge", icon(Icon::Trash2));

    ui.button("Messages");
    ui.button(&purge_toolbar);
    ui.assert_no_commands();
    assert!(ui.node(Role::Label, "Purge messages").is_some());
    assert!(ui.node(Role::Label, EAST_TARGET).is_some());
    assert!(ui.node(Role::Label, WEST_TARGET).is_none());
    assert!(
        ui.node(
            Role::Label,
            "This permanently deletes every message in 'orders' (main).",
        )
        .is_some()
    );
    ui.type_name(QUEUE);
    ui.button("Purge");
    ui.assert_purge_command(FIRST, false);

    // Navigate from the first namespace to an identically named queue in
    // the second one, then switch to its dead-letter page.
    ui.button(&format!("{} West", icon(Icon::Cable)));
    ui.button(&format!("{} Queues (1)", icon(Icon::Inbox)));
    ui.button(&format!("{} {QUEUE} (0, 2, 0)", icon(Icon::Inbox)));
    ui.button("Dead-letter (2)");
    ui.button(&purge_toolbar);
    assert!(ui.node(Role::Label, "Purge dead-letter queue").is_some());
    assert!(ui.node(Role::Label, WEST_TARGET).is_some());
    assert!(ui.node(Role::Label, EAST_TARGET).is_none());
    assert!(
        ui.node(
            Role::Label,
            "This permanently deletes every message in 'orders/$DeadLetterQueue'.",
        )
        .is_some()
    );
    ui.assert_no_commands();

    for invalid in ["", "other-queue"] {
        if !invalid.is_empty() {
            ui.type_name(invalid);
        }
        ui.assert_confirm_enabled(false);
        ui.button("Purge");
        ui.assert_no_commands();
    }

    ui.type_name(QUEUE);
    ui.assert_confirm_enabled(true);
    ui.button("Cancel");
    assert!(ui.node(Role::Button, "Purge").is_none());
    ui.assert_no_commands();

    ui.button(&purge_toolbar);
    ui.assert_confirm_enabled(false);
    ui.type_name(QUEUE);
    ui.button("Purge");
    ui.assert_purge_command(SECOND, true);
}

fn key(ui: &mut Desktop, key: Key) {
    for pressed in [true, false] {
        ui.frame(vec![InputEvent::Key {
            key,
            physical_key: Some(key),
            pressed,
            repeat: false,
            modifiers: Modifiers::NONE,
        }]);
    }
    ui.idle();
}

#[test]
fn message_grid_repeat_click_selects_one_and_escape_keeps_arrow_navigation() {
    let mut ui = Desktop::new();
    ui.button("Messages");
    let scoped = scoped_queue(FIRST);
    ui.app.tab_state(&scoped).main.rows = vec![locked_message(1, "order-001", Uuid::from_u128(10))];
    ui.idle();

    let row = ui
        .node(Role::Label, "order-001")
        .and_then(Node::bounds)
        .expect("row bounds");
    #[allow(clippy::cast_possible_truncation)] // AccessKit widens egui coordinates.
    let pos = Pos2::new(
        f64::midpoint(row.x0, row.x1) as f32,
        f64::midpoint(row.y0, row.y1) as f32,
    );
    let copy = format!("{} Copy full text", icon(Icon::Copy));
    ui.click_at(pos);
    assert_eq!(ui.app.open_entities[&scoped].main.selected, Some(0));
    assert!(ui.node(Role::Button, &copy).is_some());

    ui.click_at(pos);
    assert_eq!(ui.app.open_entities[&scoped].main.selected, Some(0));
    key(&mut ui, Key::Escape);
    assert_eq!(ui.app.open_entities[&scoped].main.selected, None);
    assert!(ui.node(Role::Button, &copy).is_none());

    key(&mut ui, Key::ArrowDown);
    assert_eq!(ui.app.open_entities[&scoped].main.selected, Some(0));
    assert!(ui.node(Role::Button, &copy).is_some());
    ui.assert_no_commands();
}

#[test]
fn message_grid_arrows_follow_filtered_rows_and_leave_search_focused() {
    let mut ui = Desktop::new();
    ui.button("Messages");
    let scoped = scoped_queue(FIRST);
    let view = &mut ui
        .app
        .open_entities
        .get_mut(&scoped)
        .expect("queue tab")
        .main;
    view.rows = (1..=48)
        .map(|seq| {
            let mut row = locked_message(seq, &format!("order-{seq:03}"), Uuid::new_v4());
            row.subject = Some(if seq % 2 == 0 { "priority" } else { "standard" }.into());
            row
        })
        .collect();
    ui.idle();

    ui.click(Role::Label, "order-002");
    key(&mut ui, Key::ArrowDown);
    assert_eq!(ui.app.open_entities[&scoped].main.selected, Some(2));
    key(&mut ui, Key::ArrowUp);
    assert_eq!(ui.app.open_entities[&scoped].main.selected, Some(1));

    ui.click(Role::ComboBox, "All columns");
    ui.button("Subject");
    ui.click(Role::TextInput, "Search messages");
    ui.frame(vec![InputEvent::Text("PRIORITY".into())]);
    ui.idle();
    key(&mut ui, Key::ArrowDown);
    assert_eq!(ui.app.open_entities[&scoped].main.selected, Some(1));
    assert_eq!(
        ui.node(Role::TextInput, "Search messages")
            .expect("search field")
            .value(),
        Some("PRIORITY"),
    );
    assert!(ui.node(Role::Label, "order-003").is_none());

    ui.click(Role::Label, "order-004");
    key(&mut ui, Key::ArrowDown);
    assert_eq!(ui.app.open_entities[&scoped].main.selected, Some(5));
    for _ in 0..23 {
        key(&mut ui, Key::ArrowDown);
    }
    assert_eq!(ui.app.open_entities[&scoped].main.selected, Some(47));
    let inspector = ui
        .node(
            Role::Button,
            &format!("{} Copy full text", icon(Icon::Copy)),
        )
        .and_then(Node::bounds)
        .expect("inspector bounds");
    assert!(ui.nodes.iter().any(|node| {
        node.role() == Role::Label
            && node.value() == Some("order-048")
            && node.bounds().is_some_and(|bounds| bounds.y1 < inspector.y0)
    }));
    ui.assert_no_commands();

    ui.click(Role::TextInput, "Search messages");
    ui.frame(vec![InputEvent::Text("nomatch".into())]);
    ui.idle();
    assert_eq!(ui.app.open_entities[&scoped].main.selected, None);
    assert!(
        ui.node(
            Role::Label,
            "No matches — clear search to show all loaded messages."
        )
        .is_some()
    );
    ui.button("Clear search");
    assert!(ui.node(Role::Label, "order-001").is_some());

    ui.click(Role::ComboBox, "Columns");
    ui.click(Role::CheckBox, "Message id");
    key(&mut ui, Key::Escape);
    assert!(ui.node(Role::Label, "order-001").is_none());
    ui.click(Role::ComboBox, "Columns");
    ui.button("Show all columns");
    assert!(ui.node(Role::Label, "order-001").is_some());
    ui.assert_no_commands();
}

#[test]
fn message_grid_resize_keeps_header_and_cells_aligned_after_release() {
    let mut ui = Desktop::new();
    ui.button("Messages");
    let scoped = scoped_queue(FIRST);
    let mut row = locked_message(1, "order-001", Uuid::from_u128(10));
    row.subject = Some("Synthetic subject".into());
    ui.app.tab_state(&scoped).main.rows = vec![row];
    ui.idle();

    let bounds = |ui: &Desktop, label| {
        ui.node(Role::Label, label)
            .and_then(Node::bounds)
            .expect("label bounds")
    };
    let before = bounds(&ui, "Subject");
    let cell_before = bounds(&ui, "Synthetic subject");
    #[allow(clippy::cast_possible_truncation)] // AccessKit widens egui coordinates.
    let divider = Pos2::new(
        (before.x0 - f64::from(ui.ctx.global_style().spacing.item_spacing.x) * 0.5) as f32,
        f64::midpoint(before.y0, before.y1) as f32,
    );
    drag_column(&mut ui, divider, 52.0);
    let header_delta = bounds(&ui, "Subject").x0 - before.x0;
    let cell_delta = bounds(&ui, "Synthetic subject").x0 - cell_before.x0;
    assert!(header_delta > 35.0, "subject moved only {header_delta}pt");
    assert!((header_delta - cell_delta).abs() < 1.0);
    assert!(ui.app.open_entities[&scoped].main.selected.is_none());
    ui.assert_no_commands();
}

#[test]
fn message_grid_resizes_the_rightmost_dlq_column() {
    let mut ui = Desktop::new();
    ui.button("Dead-letter (0)");
    let scoped = scoped_queue(FIRST);
    // Narrow glyphs fill the clipped label to within a few points of the divider.
    let reason = "i".repeat(256);
    let mut row = locked_message(1, "order-001", Uuid::from_u128(10));
    row.dead_letter_reason = Some(reason.clone());
    ui.app.tab_state(&scoped).dead_letter.rows = vec![row];
    ui.idle();

    let reason_bounds = |ui: &Desktop| {
        ui.node(Role::Label, &reason)
            .and_then(Node::bounds)
            .expect("DLQ reason cell bounds")
    };
    let before = reason_bounds(&ui);
    let header = ui
        .node(Role::Label, "DLQ reason")
        .and_then(Node::bounds)
        .expect("DLQ header bounds");
    #[allow(clippy::cast_possible_truncation)] // AccessKit widens egui coordinates.
    let divider = Pos2::new(
        (before.x1 + f64::from(ui.ctx.global_style().spacing.item_spacing.x) * 0.5) as f32,
        f64::midpoint(header.y0, header.y1) as f32,
    );
    drag_column(&mut ui, divider, -55.0);
    let after = reason_bounds(&ui);
    assert!(before.width() - after.width() > 35.0);
    assert!((before.x0 - after.x0).abs() < 1.0);
    assert!(ui.app.open_entities[&scoped].dead_letter.selected.is_none());
    ui.assert_no_commands();
}

fn drag_column(ui: &mut Desktop, divider: Pos2, delta: f32) {
    let released = divider + egui::vec2(delta, 0.0);
    let pointer = |pos, pressed| InputEvent::PointerButton {
        pos,
        button: PointerButton::Primary,
        pressed,
        modifiers: Modifiers::NONE,
    };
    ui.frame(vec![InputEvent::PointerMoved(divider)]);
    ui.frame(vec![pointer(divider, true)]);
    ui.frame(vec![InputEvent::PointerMoved(released)]);
    ui.frame(vec![pointer(released, false)]);
    ui.idle();
}

fn locked_message(sequence_number: i64, id: &str, token: Uuid) -> SiftMessage {
    SiftMessage {
        sequence_number,
        message_id: Some(id.into()),
        subject: None,
        content_type: Some("text/plain".into()),
        correlation_id: None,
        session_id: None,
        partition_key: None,
        reply_to_session_id: None,
        reply_to: None,
        to: None,
        enqueued_time: None,
        expires_at: None,
        scheduled_enqueue_time: None,
        enqueued_sequence_number: None,
        time_to_live: None,
        delivery_count: Some(1),
        state: MessageState::Active,
        lock_token: Some(token.to_string()),
        locked_until: Some(time::OffsetDateTime::now_utc() + time::Duration::seconds(60)),
        dead_letter_reason: None,
        dead_letter_error_description: None,
        dead_letter_source: None,
        broker_ids: None,
        application_properties: Vec::new(),
        body: sift_core::body::decode(id.as_bytes().to_vec()),
    }
}

#[test]
fn message_toolbar_separates_browsing_receive_and_destructive_actions() {
    let mut ui = Desktop::new();
    ui.button("Dead-letter (0)");
    let view = &mut ui.app.tab_state(&scoped_queue(FIRST)).dead_letter;
    let mut row = locked_message(101, "scheduled example", Uuid::from_u128(101));
    row.state = MessageState::Scheduled;
    row.lock_token = None;
    view.rows.push(row);
    view.deferred_seqs.push(102);
    ui.idle();
    ui.click(Role::Label, "101");

    let bounds = |role, text: &str| {
        ui.node(role, text)
            .and_then(Node::bounds)
            .unwrap_or_else(|| panic!("missing {text} bounds"))
    };
    let browse = bounds(Role::Label, "Browse");
    let receive = bounds(Role::Label, "Receive");
    let destructive = bounds(Role::Label, "Destructive");
    assert!(browse.y1 < receive.y0);
    assert!(receive.y1 < destructive.y0);
    assert!(ui.node(Role::Label, "Settlement").is_none());
    for (group, controls) in [
        (
            browse,
            vec![
                format!("{} Peek from front", icon(Icon::Search)),
                "Load more".into(),
            ],
        ),
        (
            receive,
            vec![
                format!("{} Receive with lock", icon(Icon::Download)),
                "Cancel scheduled".into(),
                format!("{} Resend…", icon(Icon::Send)),
                format!("{} Retrieve deferred (1)", icon(Icon::ArchiveRestore)),
            ],
        ),
        (
            destructive,
            vec![
                "Receive and delete…".into(),
                format!("{} Purge", icon(Icon::Trash2)),
                format!("{} Resubmit all", icon(Icon::Undo2)),
            ],
        ),
    ] {
        for control in controls {
            let button = bounds(Role::Button, &control);
            assert!(
                (group.y0..group.y1).contains(&f64::midpoint(button.y0, button.y1)),
                "{control}"
            );
        }
    }

    ui.button("Receive and delete…");
    ui.assert_no_commands();
    ui.button("Receive and delete (destructive)");
    assert!(matches!(
        ui.one_command(),
        Command::ReceiveMessages { ns: FIRST, source, mode: ReceiveMode::ReceiveAndDelete, .. }
            if source == message_source(true)
    ));
}

#[test]
fn message_summary_tracks_search_and_expired_selection_blocks_settlement() {
    let mut ui = Desktop::new();
    ui.button("Messages");
    assert!(ui.node(Role::Label, "0 loaded messages").is_some());
    assert!(ui.node(Role::Label, "Not inspecting a message").is_some());

    let scoped = scoped_queue(FIRST);
    let view = &mut ui.app.tab_state(&scoped).main;
    let active = locked_message(101, "active delivery", Uuid::from_u128(101));
    let mut expired = locked_message(102, "expired delivery", Uuid::from_u128(102));
    expired.locked_until = Some(time::OffsetDateTime::UNIX_EPOCH);
    view.rows = vec![active, expired];
    ui.idle();
    assert!(ui.node(Role::Label, "2 loaded messages").is_some());
    assert!(ui.node(Role::Label, "Lock expired").is_some());
    assert!(
        ui.nodes
            .iter()
            .filter_map(control_text)
            .any(|text| text.starts_with("Locked · ") && text.ends_with('s'))
    );

    let settle = ["Complete", "Abandon", "Defer", "Dead-letter…", "Renew lock"];
    ui.click(Role::Label, "101");
    assert!(ui.node(Role::Label, "Inspecting #101 · active").is_some());
    assert!(
        ui.nodes
            .iter()
            .filter_map(control_text)
            .any(|text| text.starts_with("Lock: ") && text.ends_with("s remaining"))
    );
    for label in settle {
        assert!(!ui.node(Role::Button, label).expect(label).is_disabled());
    }

    ui.click(Role::Label, "102");
    assert!(ui.node(Role::Label, "Inspecting #102 · active").is_some());
    assert!(
        ui.node(Role::Label, "Lock expired · Receive again to settle")
            .is_some()
    );
    for label in settle {
        assert!(ui.node(Role::Button, label).expect(label).is_disabled());
        ui.button(label);
        ui.assert_no_commands();
    }
    assert!(
        !ui.node(Role::Button, &format!("{} Resend…", icon(Icon::Send)))
            .expect("Resend")
            .is_disabled()
    );

    ui.click(Role::ComboBox, "All columns");
    ui.button("Message id");
    ui.click(Role::TextInput, "Search messages");
    ui.frame(vec![InputEvent::Text("active delivery".into())]);
    ui.idle();
    assert!(
        ui.node(Role::Label, "Showing 1 of 2 loaded messages")
            .is_some()
    );
    assert!(ui.node(Role::Label, "Not inspecting a message").is_some());
    assert!(ui.node(Role::Label, "102").is_none());
    ui.button("Clear search");
    assert!(ui.node(Role::Label, "2 loaded messages").is_some());
    assert!(ui.node(Role::Label, "102").is_some());
    ui.assert_no_commands();
}

#[test]
fn selected_lock_expires_on_idle_repaint_and_stays_in_lock_search() {
    let mut ui = Desktop::new();
    ui.button("Messages");
    let scoped = scoped_queue(FIRST);
    ui.app.tab_state(&scoped).main.rows = vec![locked_message(101, "order", Uuid::from_u128(101))];
    ui.idle();
    ui.click(Role::ComboBox, "All columns");
    ui.button("State");
    ui.click(Role::TextInput, "Search messages");
    ui.frame(vec![InputEvent::Text("Locked".into())]);
    ui.idle();
    ui.click(Role::Label, "101");
    assert_eq!(ui.app.open_entities[&scoped].main.selected, Some(0));

    // Let the inspector lay out after selection before checking delayed repaint.
    ui.idle();
    let delay = ui.frame(Vec::new());
    assert!(
        !delay.is_zero() && delay <= std::time::Duration::from_secs(1),
        "expected a countdown repaint while idle, got {delay:?}"
    );

    // Simulate the wall clock passing this same delivery's deadline before
    // the scheduled frame, without relying on a sleep or sending UI input.
    ui.app.tab_state(&scoped).main.rows[0].locked_until = Some(time::OffsetDateTime::UNIX_EPOCH);
    ui.frame(Vec::new());
    assert_eq!(ui.app.open_entities[&scoped].main.selected, Some(0));
    assert!(
        ui.node(Role::Label, "Showing 1 of 1 loaded messages")
            .is_some()
    );
    assert!(
        ui.node(Role::Label, "Lock expired · Receive again to settle")
            .is_some()
    );
    for label in ["Complete", "Abandon", "Defer", "Dead-letter…", "Renew lock"] {
        assert!(ui.node(Role::Button, label).expect(label).is_disabled());
    }
    ui.assert_no_commands();
}

#[test]
fn receive_with_lock_then_complete_only_the_clicked_message() {
    let mut ui = Desktop::new();
    ui.button("Messages");
    ui.button(&format!("{} Receive with lock", icon(Icon::Download)));

    let command = ui.one_command();
    let Command::ReceiveMessages {
        req,
        ns,
        source,
        mode,
        count,
    } = command
    else {
        panic!("expected a receive command, got {command:?}");
    };
    assert_eq!(ns, FIRST);
    assert_eq!(source, message_source(false));
    assert_eq!(mode, ReceiveMode::PeekLock);
    let scoped = scoped_queue(FIRST);
    assert_eq!(count, ui.app.config.ui.peek_batch);
    assert!(ui.app.open_entities[&scoped].main.loading);

    let first = locked_message(101, "first delivery", Uuid::from_u128(101));
    let second = locked_message(102, "second delivery", Uuid::from_u128(102));
    ui.events
        .send(Event::Messages {
            completed_at: time::OffsetDateTime::UNIX_EPOCH,
            req,
            ns,
            source,
            from_seq: None,
            received: true,
            result: Ok(vec![first.clone(), second.clone()]),
        })
        .expect("broker returns two locked messages");
    ui.idle();
    assert!(ui.node(Role::Button, "Complete").is_none());
    assert!(ui.node(Role::Label, "101").is_some());
    ui.click(Role::Label, "102");
    assert_eq!(ui.app.open_entities[&scoped].main.selected, Some(1));
    ui.assert_no_commands();
    ui.button("Complete");

    let command = ui.one_command();
    let Command::ActOnLocks {
        req,
        ns,
        source,
        selected,
        action,
    } = command
    else {
        panic!("expected a settlement command, got {command:?}");
    };
    assert_eq!(ns, FIRST);
    assert_eq!(source, message_source(false));
    assert_eq!(selected, [held_delivery(&second)]);
    assert_eq!(action, LockAction::Settle(Disposition::Complete));
    assert_eq!(ui.app.open_entities[&scoped].main.rows.len(), 2);

    ui.events
        .send(Event::LocksFinished {
            req,
            ns,
            source,
            report: lock_report(action, selected, [LockOutcome::Settled]),
        })
        .expect("broker acknowledges settlement");
    ui.idle();
    let view = &ui.app.open_entities[&scoped].main;
    assert_eq!(view.rows.len(), 1);
    assert_eq!(view.rows[0].sequence_number, first.sequence_number);
    assert_eq!(view.rows[0].lock_token, first.lock_token);
    assert!(ui.node(Role::Label, "101").is_some());
    assert!(ui.node(Role::Label, "102").is_none());
    assert!(ui.node(Role::Button, "Complete").is_none());
    assert!(
        matches!(ui.one_command(), Command::GetEntity { ns: FIRST, path, .. } if path == scoped.path),
        "refresh counts only; do not settle again"
    );
}

#[test]
fn failed_defer_does_not_advertise_retrieval_and_failed_retrieval_can_be_retried() {
    let mut ui = Desktop::new();
    ui.button("Messages");
    ui.button(&format!("{} Receive with lock", icon(Icon::Download)));
    let Command::ReceiveMessages {
        req, ns, source, ..
    } = ui.one_command()
    else {
        panic!("expected receive");
    };
    let message = locked_message(101, "defer me", Uuid::from_u128(101));
    ui.events
        .send(Event::Messages {
            completed_at: time::OffsetDateTime::UNIX_EPOCH,
            req,
            ns,
            source,
            from_seq: None,
            received: true,
            result: Ok(vec![message.clone()]),
        })
        .expect("receive response");
    ui.idle();
    ui.click(Role::Label, "101");
    let retrieve = format!("{} Retrieve deferred (1)", icon(Icon::ArchiveRestore));

    for outcome in [
        LockOutcome::NotAttempted("Defer did not start".into()),
        LockOutcome::Settled,
    ] {
        ui.button("Defer");
        let Command::ActOnLocks {
            req,
            ns,
            source,
            selected,
            action,
        } = ui.one_command()
        else {
            panic!("expected defer settlement");
        };
        assert_eq!(action, LockAction::Settle(Disposition::Defer));
        let success = outcome == LockOutcome::Settled;
        ui.events
            .send(Event::LocksFinished {
                req,
                ns,
                source,
                report: lock_report(action, selected, [outcome]),
            })
            .expect("settlement response");
        ui.idle();
        assert_eq!(ui.node(Role::Button, &retrieve).is_some(), success);
        if success {
            assert!(matches!(
                ui.one_command(),
                Command::GetEntity { ns: FIRST, .. }
            ));
        } else {
            ui.assert_no_commands();
        }
    }

    for result in [
        Err(sift_backend::BackendError::new(
            "Temporary retrieval failure",
        )),
        Ok(Vec::new()),
        Ok(vec![message]),
    ] {
        ui.button(&retrieve);
        let Command::ReceiveDeferred {
            req,
            ns,
            source,
            sequence_numbers,
        } = ui.one_command()
        else {
            panic!("expected deferred retrieval");
        };
        assert_eq!(ns, FIRST);
        assert_eq!(source, message_source(false));
        assert_eq!(sequence_numbers, [101]);
        let needs_retry = result.as_ref().map_or(true, Vec::is_empty);
        ui.events
            .send(Event::Messages {
                completed_at: time::OffsetDateTime::UNIX_EPOCH,
                req,
                ns,
                source,
                from_seq: None,
                received: true,
                result,
            })
            .expect("retrieval response");
        ui.idle();
        assert_eq!(ui.node(Role::Button, &retrieve).is_some(), needs_retry);
    }
    assert!(ui.node(Role::Label, "101").is_some());
    ui.assert_no_commands();
}

#[test]
fn purge_completion_refreshes_the_exact_target_even_without_progress() {
    let mut ui = Desktop::new();
    // Both a prefix neighbor and a same-name queue in a second namespace exist.
    let target = ScopedEntity::new(FIRST, EntityPath::Queue("orders-archive".into()));
    ui.app.tab_state(&target).info = Loadable::Loaded(EntityInfo::Queue(QueueInfo {
        properties: QueueProperties {
            name: target.path.name().into(),
            ..Default::default()
        },
        runtime: sift_mgmt::EntityRuntimeInfo::default(),
    }));
    ui.app.open_entity_tab(&target);
    ui.idle();
    ui.button("Messages");
    ui.button(&format!("{} Purge", icon(Icon::Trash2)));
    ui.click(Role::TextInput, "orders-archive");
    ui.frame(vec![InputEvent::Text("orders-archive".into())]);
    ui.idle();
    ui.button("Purge");
    let Command::StartPurge { op, ns, source } = ui.one_command() else {
        panic!("expected purge");
    };
    assert_eq!(ns, FIRST);
    assert_eq!(source.entity, target.path);
    ui.events
        .send(Event::OpFinished {
            op,
            ns,
            cancelled: false,
            result: Ok(sift_backend::OpSummary {
                kind: sift_backend::OpKind::Purge,
                processed: 0,
                target: source.to_string(),
            }),
        })
        .expect("empty purge finished");
    ui.idle();
    assert!(
        matches!(ui.one_command(), Command::GetEntity { ns: FIRST, path, .. } if path == target.path)
    );
}

#[test]
fn empty_deferred_retry_preserves_the_other_locked_delivery_for_settlement() {
    let mut ui = Desktop::new();
    let view = &mut ui.app.tab_state(&scoped_queue(FIRST)).main;
    // Two prior successful deferrals and an unrelated ordinary delivery.
    view.deferred_seqs = vec![101, 102];
    view.rows
        .push(locked_message(99, "ordinary delivery", Uuid::from_u128(99)));
    ui.button("Messages");
    let mut first = locked_message(101, "deferred delivery", Uuid::from_u128(201));
    first.state = MessageState::Deferred;
    let lock = first.lock_token.clone();
    for (wanted, returned) in [(vec![101, 102], vec![first]), (vec![102], Vec::new())] {
        let retry = wanted.len() == 1;
        if retry {
            ui.click(Role::Label, "101");
        }
        ui.button(&format!(
            "{} Retrieve deferred ({})",
            icon(Icon::ArchiveRestore),
            wanted.len()
        ));
        let Command::ReceiveDeferred {
            req,
            ns,
            source,
            sequence_numbers,
        } = ui.one_command()
        else {
            panic!("expected deferred retrieval");
        };
        assert_eq!(sequence_numbers, wanted);
        ui.events
            .send(Event::Messages {
                completed_at: time::OffsetDateTime::UNIX_EPOCH,
                req,
                ns,
                source,
                from_seq: None,
                received: true,
                result: Ok(returned),
            })
            .expect("broker retrieval reply");
        ui.idle();
        assert!(ui.node(Role::Label, "99").is_none());
        assert!(
            ui.nodes
                .iter()
                .any(|node| node.role() == Role::Label && node.value() == Some("101")),
            "still-locked A must remain in the grid"
        );
        if retry {
            assert!(
                ui.node(Role::Button, "Complete").is_some(),
                "A remains selected"
            );
        }
    }

    ui.button("Complete");
    let Command::ActOnLocks {
        req,
        ns,
        source,
        selected,
        action,
    } = ui.one_command()
    else {
        panic!("expected settlement of A");
    };
    assert_eq!(ns, FIRST);
    assert_eq!(source, message_source(false));
    assert_eq!(Some(&selected[0].lock_token), lock.as_ref());
    assert_eq!(action, LockAction::Settle(Disposition::Complete));
    ui.events
        .send(Event::LocksFinished {
            req,
            ns,
            source,
            report: lock_report(action, selected, [LockOutcome::Settled]),
        })
        .expect("broker completion reply");
    ui.idle();
    assert!(matches!(
        ui.one_command(),
        Command::GetEntity { ns: FIRST, .. }
    ));
    assert!(ui.node(Role::Label, "101").is_none());
    ui.button(&format!(
        "{} Retrieve deferred (1)",
        icon(Icon::ArchiveRestore)
    ));
    assert!(
        matches!(ui.one_command(), Command::ReceiveDeferred { ns: FIRST, sequence_numbers, .. } if sequence_numbers == [102])
    );
}

fn held_delivery(row: &SiftMessage) -> HeldDelivery {
    HeldDelivery {
        sequence_number: row.sequence_number,
        lock_token: row.lock_token.clone().expect("row is held"),
    }
}

fn lock_report(
    action: LockAction,
    selected: Vec<HeldDelivery>,
    outcomes: impl IntoIterator<Item = LockOutcome>,
) -> LockReport {
    LockReport {
        action,
        entries: selected
            .into_iter()
            .zip(outcomes)
            .map(|(delivery, outcome)| LockEntry { delivery, outcome })
            .collect(),
    }
}

#[test]
fn subscription_dlq_resubmit_refreshes_its_source_after_progress_and_tab_switch() {
    let mut ui = Desktop::new();
    let path = EntityPath::Subscription {
        topic: "sales".into(),
        name: QUEUE.into(),
    };
    let scoped = ScopedEntity::new(FIRST, path.clone());
    ui.app.tab_state(&scoped).info =
        Loadable::Loaded(EntityInfo::Subscription(sift_mgmt::SubscriptionInfo {
            properties: sift_mgmt::SubscriptionProperties {
                topic: "sales".into(),
                name: QUEUE.into(),
                ..Default::default()
            },
            runtime: sift_mgmt::EntityRuntimeInfo::default(),
        }));
    ui.app.open_entity_tab(&scoped);
    ui.idle();
    ui.button("Dead-letter (0)");
    ui.button(&format!("{} Resubmit all", icon(Icon::Undo2)));
    let Command::StartResubmit {
        op,
        ns,
        source,
        target,
    } = ui.one_command()
    else {
        panic!("expected resubmit");
    };
    assert_eq!(ns, FIRST);
    assert_eq!(source.entity, path);
    assert!(source.is_dead_letter());
    assert_eq!(target, EntityPath::Topic("sales".into()));
    let kind = sift_backend::OpKind::Resubmit;
    let target = source.to_string();
    ui.events
        .send(Event::OpProgress {
            op,
            ns,
            kind,
            done: 1,
            target: target.clone(),
        })
        .expect("broker reports progress");
    ui.idle();
    assert!(
        ui.node(
            Role::Label,
            "Resubmit 'sales/orders/$DeadLetterQueue' — 1 message(s)"
        )
        .is_some()
    );

    ui.button(&format!("{} West", icon(Icon::Cable)));
    ui.button(&format!("{} Queues (1)", icon(Icon::Inbox)));
    ui.button(&format!("{} {QUEUE} (0, 2, 0)", icon(Icon::Inbox)));
    ui.assert_no_commands();
    ui.events
        .send(Event::OpFinished {
            op,
            ns,
            cancelled: false,
            result: Ok(sift_backend::OpSummary {
                kind,
                processed: 1,
                target,
            }),
        })
        .expect("broker reports completion");
    ui.idle();
    assert!(
        matches!(ui.one_command(), Command::GetEntity { ns: FIRST, path: actual, .. } if actual == path)
    );
}
