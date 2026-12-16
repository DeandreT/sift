use super::*;
use crate::ui::{syntax::SyntaxPalette, theme};
use egui::{Event, FullOutput, Modifiers, PointerButton, Pos2, Rect, pos2, vec2};
use sift_core::config::ThemePreference;

fn primary(pos: Pos2, pressed: bool) -> Event {
    Event::PointerButton {
        pos,
        button: PointerButton::Primary,
        pressed,
        modifiers: Modifiers::NONE,
    }
}

fn delivery(sequence_number: i64, long: bool) -> SiftMessage {
    let (reason, description, json) = if long {
        (
            format!("ReasonStart {}\nReasonEnd", "X".repeat(160)),
            format!("DescriptionStart\n{}\nDescriptionEnd", "Field-".repeat(45)),
            format!(r#"{{"data":"{}"}}"#, "x".repeat(1_400_000)),
        )
    } else {
        (
            "Short reason".to_owned(),
            "Short description".to_owned(),
            r#"{"id":2}"#.to_owned(),
        )
    };
    SiftMessage {
        sequence_number,
        message_id: Some(format!("order-{sequence_number}")),
        subject: Some("Validate warehouse order".into()),
        content_type: Some("application/json".into()),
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
        delivery_count: Some(3),
        state: MessageState::Active,
        lock_token: None,
        locked_until: None,
        dead_letter_reason: Some(reason),
        dead_letter_error_description: Some(description),
        dead_letter_source: Some("orders".into()),
        broker_ids: None,
        application_properties: Vec::new(),
        body: sift_core::body::decode(json.into_bytes()),
    }
}

#[test]
fn export_scope_follows_current_filter_and_keeps_hidden_selected_rows_explicit() {
    use sift_core::message_batch::ImportedBatch;

    let mut view = MessagesView::new(50);
    view.replace_rows(vec![
        delivery(101, false),
        delivery(102, false),
        delivery(103, false),
    ]);
    view.selected = Some(2);
    view.row_selection.extend([101, 103]);
    view.table.query = "order-102".into();
    let source = MessageSource::dead_letter(sift_backend::EntityPath::Queue("orders".into()));
    let now = time::macros::datetime!(2026-12-10 00:00 UTC);
    for (scope, expected) in [
        (
            ExportScope::Loaded,
            vec!["order-101", "order-102", "order-103"],
        ),
        (ExportScope::Filtered, vec!["order-102"]),
        (ExportScope::Selected, vec!["order-101", "order-103"]),
    ] {
        let bytes = capture_rows(&mut view, &source, scope, now)
            .unwrap()
            .encode(ExportFormat::JsonLines)
            .unwrap();
        let batch = ImportedBatch::parse(&bytes).unwrap();
        let ids: Vec<_> = batch
            .items()
            .iter()
            .filter_map(|item| item.message.message_id.as_deref())
            .collect();
        assert_eq!(ids, expected);
    }
    assert!(
        view.checked_locks.is_empty(),
        "export must never select deliveries for replay"
    );
    view.table.query = "no rows match".into();
    assert!(capture_rows(&mut view, &source, ExportScope::Filtered, now).is_err());
    view.replace_rows(vec![delivery(101, false)]);
    assert!(capture_rows(&mut view, &source, ExportScope::Selected, now).is_err());
}

struct Inspector {
    ctx: egui::Context,
    view: MessagesView,
    source: MessageSource,
    connection: crate::state::Connection,
    rect: Rect,
    height_handle: egui::Id,
}

impl Inspector {
    fn new(width: f32, height: f32) -> Self {
        let ctx = egui::Context::default();
        crate::icons::install(&ctx);
        let mut view = MessagesView::new(100);
        view.rows = vec![delivery(101, true), delivery(102, false)];
        view.rows
            .extend((103..=125).map(|seq| delivery(seq, false)));
        view.selected = Some(0);
        Self {
            ctx,
            view,
            source: MessageSource::dead_letter(sift_backend::EntityPath::Queue("orders".into())),
            connection: crate::state::Connection::connecting(
                uuid::Uuid::nil(),
                "Warehouse demo".into(),
                None,
            ),
            rect: Rect::from_min_size(Pos2::ZERO, vec2(width, height)),
            height_handle: egui::Id::NULL,
        }
    }

    fn frame(&mut self, events: Vec<Event>) -> FullOutput {
        let (output, actions) = self.frame_with_actions(events);
        assert!(actions.is_empty());
        output
    }

    fn frame_with_actions(&mut self, events: Vec<Event>) -> (FullOutput, Vec<AppAction>) {
        let mut actions = Vec::new();
        let output = self.ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(self.rect),
                events,
                ..Default::default()
            },
            |ui| {
                egui::Panel::left("tree")
                    .default_size(280.0)
                    .show(ui, |ui| {
                        ui.label("Warehouse demo");
                    });
                self.height_handle = ui.id().with("message-inspector-height").with("drag");
                show(
                    ui,
                    InspectionSource::new(&self.connection, &self.source),
                    &mut self.view,
                    None,
                    MessageAccess {
                        can_send_to_source: true,
                        can_route: true,
                        requires_session: false,
                        can_pin_rule_sample: true,
                    },
                    &mut actions,
                );
            },
        );
        (output, actions)
    }

    fn idle(&mut self) -> FullOutput {
        for _ in 0..3 {
            self.frame(Vec::new());
        }
        self.frame(Vec::new())
    }

    fn wheel(&mut self, pos: Pos2, delta: f32) -> FullOutput {
        self.frame(vec![Event::PointerMoved(pos)]);
        self.frame(vec![Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: vec2(0.0, delta),
            phase: egui::TouchPhase::Move,
            modifiers: Modifiers::NONE,
        }]);
        self.idle()
    }

    fn click_and_copy(&mut self, pos: Pos2) -> String {
        self.click(pos)
            .platform_output
            .commands
            .into_iter()
            .find_map(|command| match command {
                egui::OutputCommand::CopyText(text) => Some(text),
                _ => None,
            })
            .expect("click copies text")
    }

    fn click(&mut self, pos: Pos2) -> FullOutput {
        self.frame(vec![Event::PointerMoved(pos)]);
        self.frame(vec![primary(pos, true)]);
        self.frame(vec![primary(pos, false)])
    }

    fn control(&mut self, label: &str) -> Pos2 {
        let output = self.idle();
        let (clip, shape) =
            text_shape(&output, label).unwrap_or_else(|| panic!("{label:?} is painted"));
        let bounds = shape.visual_bounding_rect();
        assert!(clip.contains_rect(bounds), "{label:?} is fully visible");
        bounds.center()
    }

    fn click_control(&mut self, label: &str) {
        let pos = self.control(label);
        self.click(pos);
    }

    fn export_body(&mut self, label: &str) -> Box<SiftMessage> {
        let output = self.idle();
        let copy = text_shape(&output, "Copy ").expect("body copy").1;
        let download = icon(Icon::Download);
        let button = output
            .shapes
            .iter()
            .find_map(|shape| {
                let egui::epaint::Shape::Text(text) = &shape.shape else {
                    return None;
                };
                let pos = text.visual_bounding_rect().center();
                (text.galley.text() == download
                    && (pos.y - copy.visual_bounding_rect().center().y).abs() < 5.0)
                    .then_some(pos)
            })
            .expect("body export beside body copy");
        self.click(button);
        let pos = self.control(label);
        self.frame(vec![Event::PointerMoved(pos)]);
        self.frame(vec![primary(pos, true)]);
        let (_, actions) = self.frame_with_actions(vec![primary(pos, false)]);
        let [action]: [AppAction; 1] = actions.try_into().expect("one save action");
        let AppAction::SaveMessageBody(message) = action else {
            panic!("Save body sends the selected message");
        };
        message
    }

    fn drag(&mut self, start: Pos2, end: Pos2) -> FullOutput {
        self.frame(vec![Event::PointerMoved(start)]);
        self.frame(vec![primary(start, true)]);
        self.frame(vec![Event::PointerMoved(end)]);
        self.frame(vec![primary(end, false)]);
        self.idle()
    }
}

fn text_shape<'a>(
    output: &'a FullOutput,
    value: &str,
) -> Option<(Rect, &'a egui::epaint::TextShape)> {
    output.shapes.iter().find_map(|shape| {
        let egui::epaint::Shape::Text(text) = &shape.shape else {
            return None;
        };
        text.galley
            .text()
            .contains(value)
            .then_some((shape.clip_rect, text))
    })
}

fn visible_property(output: &FullOutput, pane: Rect, marker: &str) -> Option<Pos2> {
    output.shapes.iter().find_map(|shape| {
        let egui::epaint::Shape::Text(text) = &shape.shape else {
            return None;
        };
        let clip = pane.intersect(shape.clip_rect).expand(1.0);
        if !text.galley.text().contains(marker) {
            return None;
        }
        text.galley.rows.iter().find_map(|row| {
            let rect = row.rect().translate(text.pos.to_vec2());
            (clip.contains_rect(rect) && row.text().contains(marker)).then_some(rect.center())
        })
    })
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn narrow_subscription_dlq_error_wraps_and_copies_only_safe_details() {
    use crate::state::MessageFetch;

    let mut fixture = Inspector::new(660.0, 850.0);
    fixture.source = MessageSource::dead_letter(sift_backend::EntityPath::Subscription {
        topic: "events".into(),
        name: "archive".into(),
    });
    let id = "00112233-4455-6677-8899-aabbccddeeff_G5";
    let error = sift_backend::BackendError::new(format!(
        r#"Remote peer closed with error Error {{ condition: AmqpError(UnauthorizedAccess), description: Some("Unauthorized access. 'Listen' claim(s) are required to perform this operation. Resource: 'sb://example.servicebus.windows.net/events/subscriptions/archive/$deadletterqueue'. TrackingId:{id}, SystemTracker:gateway5, Timestamp:..."), info: None }}"#
    ));
    fixture.view.fetch_error = Some(FetchError::new(
        &MessageFetch::Peek(crate::state::PeekRead {
            from_seq: None,
            count: 10,
            append: false,
        }),
        &fixture.source,
        &error,
    ));
    let output = fixture.idle();
    for label in [
        "Can’t peek messages · Subscription dead-letter queue (DLQ)",
        "Azure Service Bus Data Receiver",
    ] {
        let (clip, shape) = text_shape(&output, label).expect("visible inline guidance");
        assert!(clip.contains_rect(shape.visual_bounding_rect()));
    }
    assert!(text_shape(&output, id).is_none());
    assert!(text_shape(&output, "Remote peer").is_none());
    fixture.click_control("Technical details");
    let copy = fixture.control("Copy details");
    let report = fixture.click_and_copy(copy);
    assert!(report.contains(id));
    assert!(report.contains("AMQP: UnauthorizedAccess"));
    assert!(report.contains("Listen"));
    assert!(!report.contains("example.servicebus"));
    assert!(!report.contains("gateway5"));
    assert!(fixture.view.begin_fetch(
        sift_backend::RequestId(2),
        MessageFetch::Peek(crate::state::PeekRead {
            from_seq: None,
            count: 10,
            append: false
        })
    ));
    assert!(fixture.view.fetch_error.is_none());
}

#[test]
fn narrow_and_normal_inspectors_show_copy_and_both_ends_of_dlq_text() {
    for (width, height) in [(900.0, 600.0), (1100.0, 740.0)] {
        let mut fixture = Inspector::new(width, height);
        let output = fixture.idle();
        let (clip, text) = text_shape(&output, "Copy full text").expect("full copy is painted");
        assert!(
            clip.contains_rect(text.visual_bounding_rect()),
            "Copy body is fully visible"
        );
        let body = fixture.view.rows[0].body.text.clone().expect("JSON text");
        assert_eq!(
            fixture.click_and_copy(text.visual_bounding_rect().center()),
            body
        );
        let (pane, _) =
            text_shape(&output, "System properties").expect("properties side is painted");
        let pointer = pane.center();
        let markers = [
            "ReasonStart",
            "ReasonEnd",
            "DescriptionStart",
            "DescriptionEnd",
        ];
        let mut seen = markers.map(|marker| visible_property(&output, pane, marker).is_some());
        let mut copied = [false; 2];
        for _ in 0..24 {
            let output = fixture.wheel(pointer, -25.0);
            for (visible, marker) in seen.iter_mut().zip(markers) {
                *visible |= visible_property(&output, pane, marker).is_some();
            }
            for (index, marker) in ["ReasonEnd", "DescriptionEnd"].into_iter().enumerate() {
                if !copied[index]
                    && let Some(pos) = visible_property(&output, pane, marker)
                {
                    let message = &fixture.view.rows[0];
                    let expected = if index == 0 {
                        &message.dead_letter_reason
                    } else {
                        &message.dead_letter_error_description
                    };
                    let expected = expected.clone().expect("fixture diagnostic");
                    assert_eq!(fixture.click_and_copy(pos), expected);
                    copied[index] = true;
                }
            }
        }
        assert_eq!(
            seen, [true; 4],
            "{width}×{height}: scroll reaches both ends of both diagnostics"
        );
        assert_eq!(copied, [true; 2]);

        fixture.view.selected = Some(1);
        let mut output = fixture.wheel(pointer, 500.0);
        let mut short = false;
        for _ in 0..20 {
            short |= visible_property(&output, pane, "Short reason").is_some()
                && visible_property(&output, pane, "Short description").is_some();
            output = fixture.wheel(pointer, -25.0);
        }
        assert!(short, "short properties remain fully readable");
    }
}

#[test]
fn properties_divider_moves_horizontally_and_survives_reselection() {
    for (width, height) in [(900.0, 600.0), (1100.0, 740.0)] {
        let mut fixture = Inspector::new(width, height);
        let output = fixture.idle();
        let (pane, _) = text_shape(&output, "System properties").expect("initial properties panel");
        let edge = pos2(pane.min.x, pane.center().y);
        let end = edge - vec2(64.0, 0.0);
        let output = fixture.drag(edge, end);
        let (resized, _) =
            text_shape(&output, "System properties").expect("resized properties panel");
        assert!(
            pane.min.x - resized.min.x >= 56.0,
            "{width}×{height}: divider moved from {} to {}",
            pane.min.x,
            resized.min.x
        );

        for selected in [None, Some(1), Some(0)] {
            fixture.view.selected = selected;
            let output = fixture.idle();
            if selected.is_some() {
                let (current, _) =
                    text_shape(&output, "System properties").expect("properties rebound");
                assert!(
                    (current.min.x - resized.min.x).abs() <= 1.0,
                    "divider position persisted"
                );
            }
        }
    }
}

#[test]
fn grid_divider_moves_vertically_and_keeps_its_height_with_short_lists() {
    for (width, height) in [(900.0, 600.0), (1100.0, 740.0)] {
        let mut fixture = Inspector::new(width, height);
        let copy_y = |output: &FullOutput| {
            text_shape(output, "Copy full ")
                .expect("inspector is visible")
                .1
                .visual_bounding_rect()
                .center()
                .y
        };
        let initial = copy_y(&fixture.idle());
        let start = fixture
            .ctx
            .read_response(fixture.height_handle)
            .expect("grid resize handle")
            .rect
            .center();
        let resized = copy_y(&fixture.drag(start, start - vec2(0.0, 64.0)));
        assert!(
            ((initial - resized) - 64.0).abs() <= 4.0,
            "{width}×{height}: inspector top moved from {initial} to {resized}"
        );
        fixture.view.selected = None;
        fixture.idle();
        fixture.view.rows.truncate(2);
        for selection in [Some(1), Some(0)] {
            fixture.view.selected = selection;
            assert!((copy_y(&fixture.idle()) - resized).abs() <= 1.0);
        }
    }
}

fn key(key: egui::Key) -> Event {
    Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    }
}

#[test]
fn payload_triage_controls_work_at_both_desktop_sizes() {
    for (width, height) in [(900.0, 600.0), (1280.0, 800.0)] {
        let mut fixture = Inspector::new(width, height);
        fixture.view.rows.truncate(2);
        fixture.view.rows[0].body = sift_core::body::decode(
            br#"{"order":{"line.items":[{"sku":"before-sku","tag":"sku"}]}}"#.to_vec(),
        );
        fixture.view.rows[1].body = sift_core::body::decode(
            br#"{"order":{"line.items":[{"sku":"after-sku","tag":"sku"}]}}"#.to_vec(),
        );
        fixture.view.rows[1]
            .application_properties
            .push(("warehouse".into(), "Vegas".into()));

        fixture.click_control("Tree");
        fixture.control("Find: JSON tree labels and values");
        fixture.click_control("Expand all");
        fixture.click_control("\"sku\": \"before-sku\"");
        let path = fixture.control("Copy JSONPath");
        assert_eq!(
            fixture.click_and_copy(path),
            r#"$.order["line.items"][0].sku"#
        );
        let value = fixture.control("Copy value");
        assert_eq!(fixture.click_and_copy(value), "\"before-sku\"");
        fixture.click_control("Collapse all");
        assert!(text_shape(&fixture.idle(), "before-sku").is_none());

        fixture.click_control("Find in body");
        fixture.frame(vec![Event::Text("sku".into())]);
        fixture.control("1 / 3");
        fixture.control("before-sku");
        fixture.click_control("Next match");
        fixture.control("2 / 3");
        fixture.click_control("Prev match");
        fixture.control("1 / 3");

        fixture.click_control("Pin for compare");
        fixture.control("Select another message");
        fixture.click_control("order-102");
        fixture.frame(vec![key(egui::Key::ArrowUp)]);
        assert_eq!(fixture.view.selected, Some(0));
        fixture.frame(vec![key(egui::Key::ArrowDown)]);
        fixture.control("order-102");
        assert_eq!(fixture.view.selected, Some(1));
        fixture.control("Metadata changes");
        let output = fixture.idle();
        assert!(text_shape(&output, "before-sku").is_some());
        assert!(text_shape(&output, "after-sku").is_some());
        fixture.click_control("Unpin");
        let copy = fixture.control("Copy full formatted text");
        assert!(
            fixture.click_and_copy(copy).contains("after-sku"),
            "Copy body remains available after comparison"
        );
    }
}

#[test]
fn inspector_and_diff_distinguish_type_only_changes_and_show_broker_fields() {
    use sift_core::message::PropertyValue;

    let mut fixture = Inspector::new(1280.0, 900.0);
    fixture.view.rows.truncate(2);
    for (message, value) in fixture
        .view
        .rows
        .iter_mut()
        .zip([PropertyValue::Int(3), "3".into()])
    {
        message.application_properties = vec![("priority".into(), value)];
        message.partition_key = Some("warehouse-east".into());
        message.reply_to_session_id = Some("order-replies".into());
        message.enqueued_sequence_number = Some(702);
        message.scheduled_enqueue_time = Some(time::macros::datetime!(2027-01-15 14:30:25.123 UTC));
        message.dead_letter_reason = None;
        message.dead_letter_error_description = None;
    }
    let output = fixture.idle();
    for label in [
        "Partition key",
        "Reply-to session",
        "Enqueued sequence number",
        "2027-01-15T14:30:25.123Z",
        "priority",
        "Int",
        "3",
    ] {
        assert!(text_shape(&output, label).is_some(), "{label} is painted");
    }
    fixture.click_control("Pin for compare");
    fixture.click_control("order-102");
    let output = fixture.idle();
    assert!(text_shape(&output, "Int: 3").is_some());
    assert!(text_shape(&output, "String: 3").is_some());
}

#[test]
fn find_reaches_late_text_pages_and_keeps_table_arrows_local() {
    let mut fixture = Inspector::new(1280.0, 800.0);
    let payload = format!("{}\nsearch marker\n", "filler\n".repeat(150_000));
    fixture.view.rows[0].body = sift_core::body::decode(payload.into_bytes());
    fixture.click_control("Find in body");
    fixture.frame(vec![Event::Text("search marker".into())]);
    for _ in 0..10 {
        fixture.frame(Vec::new());
    }
    fixture.control("1 / 1");
    fixture.frame(vec![key(egui::Key::ArrowDown)]);
    assert_eq!(fixture.view.selected, Some(0), "search keeps typing focus");
    let output = fixture.idle();
    assert!(visible_property(&output, fixture.rect, "search marker").is_some());
}

#[test]
fn pinned_payload_survives_refresh_and_can_be_compared_from_another_source() {
    let mut fixture = Inspector::new(1280.0, 800.0);
    fixture.view.rows.truncate(1);
    fixture.view.rows[0].body = sift_core::body::decode(br#"{"state":"pinned"}"#.to_vec());
    fixture.click_control("Pin for compare");
    fixture.view.rows = vec![delivery(502, false)];
    fixture.view.invalidate_body_cache();
    let output = fixture.idle();
    assert!(text_shape(&output, r#""state": "pinned""#).is_some());

    fixture.view = MessagesView::new(100);
    fixture.view.rows.push(delivery(101, false));
    fixture.view.selected = Some(0);
    fixture.source.entity = sift_backend::EntityPath::Queue("returns".into());
    fixture.source.sub_queue = MessageSubQueue::Main;
    fixture.click_control("Compare");
    let output = fixture.idle();
    assert!(text_shape(&output, r#""state": "pinned""#).is_some());
    fixture.click_control("Unpin");
    assert!(text_shape(&fixture.idle(), "Pinned:").is_none());
}

#[test]
fn compare_accepts_exact_64_mib_and_bounds_the_preview() {
    use std::time::Instant;

    const BODY_BYTES: usize = 67_108_864;
    let mut fixture = Inspector::new(1280.0, 900.0);
    fixture.view.rows.truncate(2);
    for row in &mut fixture.view.rows {
        let mut bytes = Vec::with_capacity(BODY_BYTES + 1);
        bytes.resize(BODY_BYTES - 2, b'a');
        bytes.extend_from_slice("é".as_bytes());
        row.body = sift_core::body::decode(bytes);
        row.content_type = Some("text/plain".into());
    }

    let pin = fixture.control("Pin for compare");
    let start = Instant::now();
    fixture.click(pin);
    let pin_elapsed = start.elapsed();
    let selected = fixture.control("order-102");
    let start = Instant::now();
    let same = fixture.click(selected);
    let same_elapsed = start.elapsed();
    assert!(text_shape(&same, "No payload changes.").is_some());

    // Replace one UTF-8 code point, keeping both byte counts exactly at the
    // per-message limit. Only the last byte (a UTF-8 continuation) is different.
    let body = &mut fixture.view.rows[1].body;
    body.bytes[BODY_BYTES - 2..].copy_from_slice("ê".as_bytes());
    body.text
        .as_mut()
        .expect("readable body")
        .replace_range(BODY_BYTES - 2.., "ê");
    fixture.view.invalidate_body_cache();
    let start = Instant::now();
    let changed = fixture.frame(Vec::new());
    let changed_elapsed = start.elapsed();
    assert!(text_shape(&changed, "Payloads differ at byte 67108864.").is_some());
    assert!(text_shape(&changed, "Partial preview: first difference only.").is_some());
    assert!(text_shape(&changed, "No payload changes.").is_none());
    for marker in ["é\"", "ê\""] {
        let (_, shape) = text_shape(&changed, marker).expect("UTF-8 context is painted");
        assert!(
            shape.galley.text().len() < 256,
            "only bounded context is laid out"
        );
    }

    let start = Instant::now();
    for _ in 0..30 {
        let cached = fixture.frame(Vec::new());
        assert!(text_shape(&cached, "Payloads differ at byte 67108864.").is_some());
    }
    let cached_elapsed = start.elapsed();
    eprintln!(
        "64 MiB inspector: pin={pin_elapsed:?}, equal selection={same_elapsed:?}, \
         changed frame={changed_elapsed:?}, 30 unchanged frames={cached_elapsed:?}"
    );

    let body = &mut fixture.view.rows[1].body;
    body.bytes.push(b'!');
    body.text.as_mut().expect("readable body").push('!');
    fixture.view.invalidate_body_cache();
    let over = fixture.frame(Vec::new());
    assert!(
        text_shape(
            &over,
            "Selected message: body exceeds the 64 MiB per-message comparison limit"
        )
        .is_some()
    );
    assert!(text_shape(&over, "No payload changes.").is_none());
}

#[test]
fn entering_compare_reveals_the_only_find_hit_in_a_later_change() {
    let mut fixture = Inspector::new(900.0, 600.0);
    fixture.view.rows.truncate(2);
    let context = "unchanged context ".repeat(300);
    for (row, side) in fixture.view.rows.iter_mut().zip(["old", "new"]) {
        row.content_type = Some("text/plain".into());
        row.body =
            sift_core::body::decode(format!("{side}-first\n{context}\n{side}-last").into_bytes());
    }
    fixture.click_control("Pin for compare");
    fixture.click_control("order-102");
    fixture.click_control("Text");
    fixture.click_control("Find in body");
    fixture.frame(vec![Event::Text("new-last".into())]);
    fixture.click_control("Compare");
    fixture.control("1 / 1");
    assert!(visible_property(&fixture.idle(), fixture.rect, "+ new-last").is_some());
}

#[test]
fn comparison_scrolls_to_each_match_inside_one_wrapped_line() {
    let mut fixture = Inspector::new(900.0, 600.0);
    fixture.view.rows.truncate(2);
    let line = format!("match-first {} match-last", "filler ".repeat(1600));
    fixture.view.rows[0].body = sift_core::body::decode(line.into_bytes());
    fixture.view.rows[0].content_type = Some("text/plain".into());
    fixture.click_control("Pin for compare");
    fixture.click_control("order-102");
    fixture.click_control("Find in body");
    fixture.frame(vec![Event::Text("match-".into())]);
    fixture.control("1 / 2");
    assert!(visible_property(&fixture.idle(), fixture.rect, "match-first").is_some());
    fixture.click_control("Next match");
    fixture.control("2 / 2");
    assert!(visible_property(&fixture.idle(), fixture.rect, "match-last").is_some());
}

#[test]
fn xml_inspector_supports_raw_toggle_language_override_and_layered_find() {
    let mut fixture = Inspector::new(1280.0, 800.0);
    fixture.view.rows.truncate(1);
    let raw_xml = r#"<order id="42"><item>sku-alpha</item><item>sku-beta</item></order>"#;
    fixture.view.rows[0].body = sift_core::body::decode(raw_xml.as_bytes().to_vec());
    fixture.view.rows[0].content_type = Some("application/xml".into());

    // Text mode shows pretty-printed XML with Auto (XML) detected and multiple syntax colors.
    fixture.control("Auto (XML)");
    let output = fixture.idle();
    let (_, shape) = text_shape(&output, "sku-alpha").expect("pretty XML body painted");
    assert!(shape.galley.text().contains("\n  <item>sku-alpha</item>"));
    let colors: std::collections::HashSet<egui::Color32> = shape
        .galley
        .job
        .sections
        .iter()
        .map(|sec| sec.format.color)
        .collect();
    assert!(
        colors.len() >= 3,
        "XML syntax highlighting paints multiple token colors"
    );

    // Find uses its own colors for matches and keeps unmatched syntax intact.
    fixture.click_control("Find in body");
    fixture.frame(vec![Event::Text("sku-".into())]);
    fixture.control("1 / 2");
    let output = fixture.idle();
    let (_, shape) = text_shape(&output, "sku-alpha").expect("highlighted XML under Find");
    let palette = SyntaxPalette::new(theme::current(&fixture.ctx).palette());
    assert!(
        shape
            .galley
            .job
            .sections
            .iter()
            .any(|sec| sec.format.background == palette.find_active_bg),
        "active Find match background present"
    );
    assert!(
        shape
            .galley
            .job
            .sections
            .iter()
            .any(|sec| sec.format.color == palette.tag),
        "XML tag syntax color stays intact while Find is active"
    );

    // Raw mode exposes the exact original single-line XML for inspection and copying.
    fixture.click_control("Raw");
    let copy = fixture.control("Copy full raw text");
    assert_eq!(fixture.click_and_copy(copy), raw_xml);

    // Manual language override switches from Auto (XML) to Plain.
    fixture.click_control("Auto (XML)");
    fixture.click_control("Plain");
    let output = fixture.idle();
    let (_, shape) = text_shape(&output, "sku-alpha").expect("Plain override painted");
    assert!(
        !shape
            .galley
            .job
            .sections
            .iter()
            .any(|sec| sec.format.color == palette.tag),
        "Plain override disables XML syntax colors"
    );
}

fn gzip_fixture(bytes: &[u8]) -> Vec<u8> {
    use std::io::Write as _;

    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder.write_all(bytes).expect("gzip input");
    encoder.finish().expect("gzip bytes")
}

#[test]
fn inspector_labels_decoded_gzip_search_and_original_export() {
    const SIZE: usize = 1_400_000;
    let first = "{\"first\":\"scope-marker\",\n\"data\":\"";
    let last = "\",\n\"last\":\"scope-marker\"}";
    let json = format!(
        "{first}{}{last}",
        "x".repeat(SIZE - first.len() - last.len())
    );
    let compressed = gzip_fixture(json.as_bytes());
    let mut fixture = Inspector::new(1280.0, 800.0);
    fixture.view.rows[0].body = sift_core::body::decode(compressed.clone());

    fixture.control("Find: all pages");
    fixture.control("Bytes 1–32768 of 1400000");
    fixture.click_control("Find in body");
    let first_scan = fixture.frame(vec![Event::Text("scope-marker".into())]);
    assert!(text_shape(&first_scan, "Searching…").is_some());
    assert!(text_shape(&first_scan, "1 / 1").is_some());
    for _ in 0..12 {
        fixture.frame(Vec::new());
    }
    fixture.control("Search complete");
    fixture.control("1 / 2");
    fixture.click_control("Next match");
    fixture.control("2 / 2");
    fixture.control("Page 43 of 43");
    fixture.control("Bytes 1376257–1400000 of 1400000");
    let copy = fixture.control("Copy full decoded gzip text");
    assert_eq!(fixture.click_and_copy(copy), json);
    let exported = fixture.export_body(&format!(
        "Save original gzip body... ({} B)",
        compressed.len()
    ));
    assert_eq!(crate::message_files::body_bytes(&exported), compressed);
    fixture.click_control("Prev match");
    fixture.control("Page 1 of 43");

    // The decoder displays the first member of a concatenated gzip body. Its
    // output is still searchable, but the copy action must say it's a preview.
    fixture.view.rows[0].body = sift_core::body::decode([compressed.as_slice(); 2].concat());
    fixture.view.invalidate_body_cache();
    let preview = fixture.control("Copy decoded gzip preview");
    assert_eq!(fixture.click_and_copy(preview), json);
}

#[test]
fn inspector_labels_formatted_gzip_and_base64_previews() {
    let mut fixture = Inspector::new(1280.0, 800.0);
    let formatted = "{\n  \"a\": 1\n}";
    fixture.view.rows[0].body = sift_core::body::decode(gzip_fixture(br#"{"a":1}"#));
    let copy = fixture.control("Copy full formatted gzip-decoded text");
    assert_eq!(fixture.click_and_copy(copy), formatted);

    let first = gzip_fixture(b"eyJhIjoxfQ==");
    let second = gzip_fixture(b"another member");
    fixture.view.rows[0].body = sift_core::body::decode([first, second].concat());
    fixture.view.invalidate_body_cache();
    fixture.click_control("Base64");
    let copy = fixture.control("Copy Base64-decoded preview");
    assert_eq!(fixture.click_and_copy(copy), formatted);
    assert!(text_shape(&fixture.idle(), "Copy full Base64-decoded text").is_none());
}

#[test]
fn inspector_labels_copy_and_save_by_representation_in_raw_tree_and_hex() {
    let mut fixture = Inspector::new(1280.0, 800.0);
    let json = r#"{"key":"value"}"#;
    fixture.view.rows[0].body = sift_core::body::decode(json.as_bytes().to_vec());
    let formatted = fixture.view.rows[0]
        .body
        .text
        .clone()
        .expect("formatted JSON");
    fixture.click_control("Raw");
    let copy = fixture.control("Copy full raw text");
    assert_eq!(fixture.click_and_copy(copy), json);
    fixture.click_control("Tree");
    fixture.control("Copy JSONPath");
    let copy = fixture.control("Copy full formatted text");
    assert_eq!(fixture.click_and_copy(copy), formatted);
    fixture.click_control("Hex");
    fixture.control("hex of original body bytes");
    let copy = fixture.control("Copy full formatted text");
    assert_eq!(fixture.click_and_copy(copy), formatted);

    let bytes = vec![0xff; 4099];
    fixture.view.rows[0].body = sift_core::body::decode(bytes.clone());
    fixture.view.invalidate_body_cache();
    fixture.control("Page 1 of 2");
    fixture.control("Bytes 1–4096 of 4099");
    let copy = fixture.control("Copy full hex dump");
    assert_eq!(fixture.click_and_copy(copy), hex_dump(&bytes, usize::MAX));
    let exported = fixture.export_body("Save original binary body... (4099 B)");
    assert_eq!(crate::message_files::body_bytes(&exported), bytes);

    fixture.view.rows[0].body = DecodedBody::amqp_value("rendered".into());
    fixture.view.invalidate_body_cache();
    let copy = fixture.control("Copy rendered AMQP value");
    assert_eq!(fixture.click_and_copy(copy), "rendered");
    let exported = fixture.export_body("Save rendered AMQP value... (8 B)");
    assert_eq!(crate::message_files::body_bytes(&exported), b"rendered");
}

#[test]
fn inspector_distinguishes_capped_matches_from_a_complete_count() {
    let mut fixture = Inspector::new(1280.0, 800.0);
    fixture.view.rows[0].body = sift_core::body::decode("word ".repeat(4097).into_bytes());
    fixture.click_control("Find in body");
    fixture.frame(vec![Event::Text("word".into())]);
    fixture.control("1 / 4096+");
    fixture.control("Showing only the first 4096 matches");
    assert!(text_shape(&fixture.idle(), "Search complete").is_none());
}

#[test]
fn compare_keeps_pin_identity_and_visits_body_and_typed_property_changes() {
    use sift_core::message::PropertyValue;

    let mut fixture = Inspector::new(1280.0, 900.0);
    fixture.connection.name = "Northstar East".into();
    fixture.connection.environment = Some(sift_core::config::ProfileEnvironment::Prod);
    fixture.source = MessageSource::dead_letter(sift_backend::EntityPath::Subscription {
        topic: "shipping".into(),
        name: "orders".into(),
    });
    let mut pinned = delivery(741, false);
    pinned.content_type = Some("text/plain".into());
    let baseline_lines = "before\n".repeat(18);
    pinned.body = sift_core::body::decode(
        format!("start\n{baseline_lines}keep-one\nonly-removed\nkeep-two\nend").into_bytes(),
    );
    pinned.application_properties = vec![
        ("priority".into(), PropertyValue::Int(3)),
        ("removed".into(), "old".into()),
    ];
    let mut current = pinned.clone();
    current.body = sift_core::body::decode(
        b"start\nafter-first\nkeep-one\nkeep-two\nonly-added\nend".to_vec(),
    );
    current.application_properties = vec![
        ("priority".into(), "3".into()),
        ("added".into(), PropertyValue::Bool(true)),
    ];

    fixture.view.rows = vec![pinned];
    fixture.click_control("Pin for compare");
    fixture.control("Northstar East");

    // A different profile with the same full entity, subqueue, and sequence
    // still compares. A fresh view models a second tab with its own controls.
    fixture.connection.profile_id = uuid::Uuid::from_u128(2);
    fixture.connection.name = "Northstar West".into();
    fixture.connection.environment = Some(sift_core::config::ProfileEnvironment::Staging);
    fixture.view = MessagesView::new(100);
    fixture.view.rows = vec![current];
    fixture.view.selected = Some(0);
    fixture.click_control("Compare");
    fixture.view.invalidate_body_cache();
    fixture.control("Northstar East");
    fixture.control("Northstar West");
    fixture.control(" Prod ");
    fixture.control(" Staging ");
    let output = fixture.idle();
    assert_eq!(
        output
            .shapes
            .iter()
            .filter(|shape| {
                matches!(&shape.shape, egui::epaint::Shape::Text(text)
                if text.galley.text() == "subscription shipping/orders · Dead-letter · #741")
            })
            .count(),
        2,
    );

    fixture.control("Change 1 of 6 · Body");
    fixture.click_control("Find in body");
    fixture.frame(vec![Event::Text("after-first".into())]);
    fixture.control("1 / 1");
    for (status, snippet) in [
        ("Change 2 of 6 · Body", "− only-removed"),
        ("Change 3 of 6 · Body", "+ only-added"),
        ("Change 4 of 6 · Property", "Custom · added"),
        ("Change 5 of 6 · Property", "Custom · priority"),
        ("Change 6 of 6 · Property", "Custom · removed"),
    ] {
        fixture.click_control("Next change");
        fixture.control(status);
        assert!(
            visible_property(&fixture.idle(), fixture.rect, snippet).is_some(),
            "{snippet}"
        );
    }
    fixture.click_control("Next change");
    fixture.control("Change 6 of 6 · Property");
    fixture.click_control("Prev change");
    fixture.control("Change 5 of 6 · Property");
    fixture.control("− Int: 3");
    fixture.control("+ String: 3");
    fixture.click_control("Prev change");
    fixture.control("Change 4 of 6 · Property");
    fixture.click_control("Prev change");
    fixture.control("Change 3 of 6 · Body");
    assert!(visible_property(&fixture.idle(), fixture.rect, "+ only-added").is_some());

    // A fresh inspector can replace the app-wide pin from Text in one click.
    fixture.view.inspector = MessageInspector::default();
    assert!(text_shape(&fixture.idle(), "Next change").is_none());
    fixture.click_control("Replace pin with current message");
    fixture.control("Select another message");
    let replaced = fixture.idle();
    assert!(text_shape(&replaced, "Northstar East").is_none());
    assert!(text_shape(&replaced, "Next change").is_none());

    // The new pin keeps the previous West environment and exact subqueue.
    fixture.source.sub_queue = MessageSubQueue::TransferDeadLetter;
    fixture.connection.environment = None;
    fixture.view.invalidate_body_cache();
    fixture.control(" Staging ");
    fixture.control("Unset");
    fixture.control("shipping/orders · Transfer dead-letter · #741");
    fixture.control("No payload changes.");
    fixture.control("No metadata changes.");
    assert!(text_shape(&fixture.idle(), "Next change").is_none());
}

#[test]
fn compare_reveals_its_only_change_below_wrapped_context() {
    let mut fixture = Inspector::new(900.0, 600.0);
    let unchanged = "unchanged message context ".repeat(200);
    let mut message = delivery(741, false);
    message.content_type = Some("text/plain".into());
    message.body = sift_core::body::decode(format!("{unchanged}\nold-state").into_bytes());
    let mut other = message.clone();
    other.body = sift_core::body::decode(format!("{unchanged}\nnew-state").into_bytes());
    fixture.view.rows = vec![message];
    fixture.click_control("Pin for compare");

    let original_profile = fixture.connection.profile_id;
    let original_view = std::mem::replace(&mut fixture.view, MessagesView::new(100));
    fixture.connection.profile_id = uuid::Uuid::from_u128(2);
    fixture.view.rows = vec![other];
    fixture.view.selected = Some(0);
    fixture.click_control("Compare");
    fixture.control("Change 1 of 1 · Body");
    let output = fixture.idle();
    for marker in ["− old-state", "+ new-state"] {
        assert!(
            visible_property(&output, fixture.rect, marker).is_some(),
            "{marker} must be visible without navigation"
        );
    }

    // The fixture shares a widget ID across tabs. Clear the previous scroll
    // position so the final visibility check needs the new comparison's jump.
    let edit = visible_property(&output, fixture.rect, "− old-state").expect("first change");
    let top = fixture.wheel(edit, 10_000.0);
    assert!(visible_property(&top, fixture.rect, "− old-state").is_none());

    fixture.click_control("Text");
    fixture.click_control("Replace pin with current message");
    fixture.connection.profile_id = original_profile;
    fixture.view = original_view;
    fixture.control("Change 1 of 1 · Body");
    let output = fixture.idle();
    for marker in ["− new-state", "+ old-state"] {
        assert!(
            visible_property(&output, fixture.rect, marker).is_some(),
            "{marker} must be visible on the original tab after replacement"
        );
    }
}

#[test]
fn compare_navigates_only_computed_changes_when_the_body_is_unavailable() {
    let mut fixture = Inspector::new(1280.0, 800.0);
    let mut empty = delivery(741, false);
    empty.content_type = Some("text/plain".into());
    empty.body = DecodedBody::empty();
    fixture.view.rows = vec![empty.clone()];
    fixture.click_control("Pin for compare");

    fixture.connection.profile_id = uuid::Uuid::from_u128(2);
    fixture.view.invalidate_body_cache();
    fixture.control("No payload changes.");
    assert!(text_shape(&fixture.idle(), "Next change").is_none());

    fixture.view.rows[0].body = sift_core::body::decode(vec![b'x'; MAX_INLINE_TEXT_BYTES + 1]);
    fixture.view.invalidate_body_cache();
    let partial = fixture.idle();
    assert!(text_shape(&partial, "Partial preview: first difference only.").is_some());
    assert!(text_shape(&partial, "Next change").is_none());

    empty.body = sift_core::body::decode(vec![0xff, 0xfe]);
    empty.application_properties =
        vec![("priority".into(), sift_core::message::PropertyValue::Int(3))];
    fixture.view.rows[0] = empty;
    fixture.view.invalidate_body_cache();
    fixture.control("Payload diff unavailable");
    fixture.control("Property change 1 of 1");
    fixture.control("+ Int: 3");
}

#[test]
fn live_theme_switch_updates_cached_syntax_and_find_palettes() {
    let mut fixture = Inspector::new(1280.0, 800.0);
    fixture.view.rows.truncate(1);
    let raw_xml = r#"<order id="42"><item>sku-alpha</item><item>sku-beta</item></order>"#;
    fixture.view.rows[0].body = sift_core::body::decode(raw_xml.as_bytes().to_vec());
    fixture.view.rows[0].content_type = Some("application/xml".into());

    let mut cache = theme::ThemeCache::default();
    cache.sync(
        &fixture.ctx,
        ThemePreference::Dark,
        "sift-dark",
        "sift-light",
        &[],
        None,
    );
    fixture.click_control("Find in body");
    fixture.frame(vec![Event::Text("sku-".into())]);
    fixture.control("1 / 2");

    for (preference, dark_id) in [
        (ThemePreference::Dark, "sift-dark"),
        (ThemePreference::Dark, "dracula"),
        (ThemePreference::Light, "dracula"),
        (ThemePreference::Dark, "sift-dark"),
    ] {
        let (active, _) = cache.sync(&fixture.ctx, preference, dark_id, "sift-light", &[], None);
        let expected_palette = SyntaxPalette::new(active.palette());
        let output = fixture.idle();
        let (_, shape) = text_shape(&output, "sku-alpha").expect("highlighted XML painted");
        assert!(
            shape
                .galley
                .job
                .sections
                .iter()
                .any(|sec| sec.format.color == expected_palette.tag),
            "{preference:?} {dark_id}: XML tag color must follow live theme switch"
        );
        assert!(
            shape
                .galley
                .job
                .sections
                .iter()
                .any(|sec| sec.format.background == expected_palette.find_inactive_bg),
            "{preference:?} {dark_id}: inactive Find highlight must follow live theme switch"
        );
    }
}
