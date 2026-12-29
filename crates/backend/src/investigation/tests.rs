mod search_cases;

use crossbeam_channel::{bounded, never};
use sift_core::message::PropertyValue;
use time::macros::datetime;
use uuid::Uuid;

use super::*;
use crate::{Command, RequestId};

fn target(id: u128, name: &str) -> Target {
    Target {
        profile: Uuid::from_u128(id),
        host: format!("sample-{id}.servicebus.windows.net"),
        source: MessageSource::dead_letter(EntityPath::Subscription {
            topic: "events".into(),
            name: name.into(),
        }),
        broker_count: Some(99),
    }
}

fn row(seq: i64, reason: Option<&str>, class: i32) -> InspectedMessage {
    let mut metadata = crate::demo::sample_message(seq, "events", true);
    metadata.enqueued_time = Some(datetime!(2025-01-01 00:00 UTC) - time::Duration::hours(seq));
    metadata.dead_letter_reason = reason.map(str::to_owned);
    metadata.dead_letter_error_description = Some("text\n".repeat(100));
    metadata.application_properties = vec![
        ("class".into(), PropertyValue::Int(class)),
        (
            "other".into(),
            PropertyValue::String("private-field".into()),
        ),
    ];
    metadata.message_id = Some("private-id".into());
    let mut row = crate::archive::loaded(metadata).expect("fixture");
    row.body = InspectedBody::Data {
        size_bytes: 5,
        payload: None,
        gzip_header: false,
    };
    row
}

#[test]
fn duplicate_detection_folds_case_but_keeps_profile_and_kind() {
    let original = target(1, "Audit");
    let mut alias = target(1, "audit");
    alias.source = MessageSource::dead_letter(EntityPath::Subscription {
        topic: "EVENTS".into(),
        name: "AUDIT".into(),
    });
    assert!(original.matches_entity(&alias.source.entity));
    let limits = Limits::default();
    assert!(limits.validate(&[original.clone(), alias.clone()]).is_err());
    assert!(original.label().contains("Audit"));
    let mut queue = target(1, "unused");
    queue.source = MessageSource::dead_letter(EntityPath::Queue("Audit".into()));
    assert!(!queue.matches_entity(&alias.source.entity));
    alias.source = MessageSource::dead_letter(EntityPath::Queue("AUDIT".into()));
    assert!(limits.validate(&[queue.clone(), alias]).is_err());
    let distinct = [queue, original, target(2, "audit")];
    assert!(limits.validate(&distinct).is_ok());
}

#[test]
fn mixed_sources_keep_independent_groups_coverage_and_safe_drill_down() {
    let targets = vec![
        target(1, "audit"),
        target(2, "audit"),
        target(1, "empty"),
        target(1, "partial"),
    ];
    let limits = Limits {
        property: Some("class".into()),
        ..Limits::default()
    };
    let mut updates = Vec::new();
    let report = investigate(
        targets,
        limits,
        &never(),
        |probe| match probe.index {
            1 => Err(Stop::SourceError),
            2 => probe.scan(|_| Ok(vec![])),
            3 => probe.scan(|page| match page.from {
                0 => Ok(vec![row(1, None, 1)]),
                _ => Err(Stop::SourceError),
            }),
            _ => probe.scan(|page| match page.from {
                0 => Ok(vec![row(1, Some("expired"), 1), row(2, None, 1)]),
                3 => Ok(vec![
                    row(3, Some("expired"), 1),
                    row(4, Some("expired"), 2),
                    row(5, Some("rejected"), 1),
                ]),
                _ => Ok(vec![]),
            }),
        },
        |update| {
            updates.push(update);
            Ok(())
        },
    )
    .expect("report");
    assert_eq!(report.inspected, 6);
    assert_eq!(report.body_bytes, 30);
    let sources = &report.sources;
    assert_eq!(sources[0].coverage, Coverage::Complete);
    assert_eq!(sources[1].coverage, Coverage::Unavailable);
    assert_eq!(sources[2].coverage, Coverage::Empty);
    assert_eq!(sources[3].coverage, Coverage::Incomplete);
    assert_ne!(sources[0].target.label(), sources[1].target.label());
    assert_eq!(sources[0].target.broker_count, Some(99));
    assert_eq!(sources[0].groups.len(), 4);
    assert!(sources[0].groups[1].reason.is_none());
    let group = &sources[0].groups[0];
    assert_eq!(group.messages.len(), 2);
    assert_eq!(group.messages[1].sequence, "3");
    assert_eq!(group.oldest, Some(datetime!(2024-12-31 21:00 UTC)));
    assert_eq!(group.newest, Some(datetime!(2024-12-31 23:00 UTC)));
    assert_eq!(updates.iter().filter(|u| u.finished.is_some()).count(), 4);
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("report.json");
    report.export(&path).expect("new file");
    assert_eq!(report.export(&path), Err(Stop::OutputError));
    let text = std::fs::read_to_string(path).expect("export");
    assert!(!text.contains("private-") && !text.contains("payload"));
    let json: serde_json::Value = serde_json::from_str(&text).expect("json");
    let detail = &json["sources"][0]["groups"][0]["messages"][0];
    assert_eq!(detail["sequence"], "1");
    let sample = detail["description"].as_str().expect("sample");
    assert_eq!(sample.chars().count(), 201);
    assert!(!sample.contains('\n'));
}

#[test]
fn final_progress_interruption_does_not_erase_completed_rows_or_invent_times() {
    for stop in [Stop::Cancelled, Stop::TimeLimit, Stop::OutputError] {
        let report = investigate(
            vec![target(1, "audit")],
            Limits::default(),
            &never(),
            |probe| {
                probe.scan(|page| {
                    if page.from != 0 {
                        return Ok(Vec::new());
                    }
                    let mut unknown = row(1, None, 0);
                    unknown.metadata.enqueued_time = None;
                    Ok(vec![unknown, row(2, None, 0)])
                })
            },
            |update| {
                if update.finished.is_some() {
                    return Err(stop);
                }
                Ok(())
            },
        )
        .expect("report");
        let source = &report.sources[0];
        assert_eq!(source.coverage, Coverage::Complete);
        assert_eq!(source.inspected, 2);
        let group = &source.groups[0];
        assert!(group.messages[0].enqueued.is_none());
        assert_eq!(group.oldest, Some(datetime!(2024-12-31 22:00 UTC)));
        assert_eq!(group.newest, group.oldest);
        assert_eq!(report.progress_stop, Some(stop));
    }
}

#[test]
fn unsupported_body_keeps_valid_prefix_independent_of_page_width() {
    for width in 1..=4 {
        let report = investigate(
            vec![target(1, "audit")],
            Limits::default(),
            &never(),
            |probe| {
                probe.scan(|page| {
                    let mut rows = Vec::new();
                    for seq in (page.from..4).take(width) {
                        let mut item = row(seq, Some("expired"), 1);
                        if seq == 2 {
                            item.body = InspectedBody::Sequence;
                        }
                        rows.push(item);
                    }
                    Ok(rows)
                })
            },
            |update| {
                if update.finished.is_some() {
                    return Err(Stop::Cancelled);
                }
                Ok(())
            },
        )
        .expect("report");
        assert_eq!(report.inspected, 2);
        assert_eq!(report.body_bytes, 10);
        assert_eq!(report.sources[0].stop, Stop::UnsupportedBody);
        assert_eq!(report.sources[0].groups[0].messages[1].sequence, "1");
        assert_eq!(report.progress_stop, Some(Stop::Cancelled));
    }
}

#[test]
fn per_source_and_total_limits_cancellation_and_timeout_never_imply_empty() {
    for (count, bytes, expected) in [(1, 50, Stop::CountLimit), (5, 5, Stop::ByteLimit)] {
        let limits = Limits {
            total: count * 2,
            per_source: count,
            source_bytes: bytes,
            total_bytes: bytes * 2,
            ..Limits::default()
        };
        let report = investigate(
            vec![target(1, "a"), target(1, "b"), target(1, "c")],
            limits,
            &never(),
            |probe| probe.scan(|page| Ok(vec![row(page.from, None, 0)])),
            |_| Ok(()),
        )
        .expect("bounded");
        assert_eq!(report.inspected, 2);
        assert_eq!(report.sources[0].stop, expected);
        assert_eq!(report.sources[1].coverage, Coverage::Incomplete);
        assert_eq!(report.sources[2].coverage, Coverage::NotStarted);
    }
    let (send, cancel) = bounded(1);
    let report = investigate(
        vec![target(1, "a"), target(1, "b"), target(1, "c")],
        Limits::default(),
        &cancel,
        |probe| match probe.index {
            0 => {
                probe.bounds.until = Instant::now();
                probe.scan(|_| panic!("expired read"))
            }
            1 => probe.scan(|page| Ok(vec![row(page.from, None, 0)])),
            _ => panic!("cancelled source started"),
        },
        |update| {
            if update.inspected == 1 && update.finished.is_none() {
                send.send(()).expect("cancel");
            }
            Ok(())
        },
    )
    .expect("partial");
    assert_eq!(report.sources[0].stop, Stop::TimeLimit);
    assert_eq!(report.sources[1].inspected, 1);
    assert_eq!(report.sources[1].stop, Stop::Cancelled);
    assert_eq!(report.sources[2].coverage, Coverage::NotStarted);
}

#[test]
fn only_metadata_peek_is_dispatched_and_reconnect_does_not_retarget() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let handle = BackendHandle::new(tx);
    let selected = target(1, "audit");
    let route = RouteConnection {
        ns: selected.profile,
        generation: RequestId(7),
    };
    let worker = std::thread::spawn(move || {
        let Command::OpenArchive(mut reader) = rx.blocking_recv().expect("request") else {
            panic!("not inspection");
        };
        assert_eq!(reader.route, route);
        assert!(reader.metadata_only);
        assert!(reader.source.is_dead_letter());
        let (_, reply) = reader.requests.blocking_recv().expect("page");
        reply.send(Err(Stop::SourceError)).expect("retired");
        assert!(rx.blocking_recv().is_none());
    });
    let report = investigate(
        vec![selected],
        Limits::default(),
        &never(),
        |probe| probe.peek(&handle, route),
        |_| Ok(()),
    )
    .expect("coverage");
    drop(handle);
    worker.join().expect("no other commands");
    assert_eq!(report.sources[0].coverage, Coverage::Unavailable);
}
