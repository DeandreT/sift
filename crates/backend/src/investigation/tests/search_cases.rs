use super::*;
use crate::investigation::search::{InspectError, Mode, Query};

fn plan(mode: Mode) -> Query {
    let mut targets = vec![
        target(1, "intake"),
        target(1, "store"),
        target(2, "audit"),
        target(3, "missing"),
    ];
    targets[0].source = MessageSource::main(EntityPath::Queue("intake".into()));
    targets[1].source = MessageSource::main(targets[1].source.entity.clone());
    for selected in &mut targets {
        selected.broker_count = None;
    }
    Query {
        version: 1,
        targets,
        limits: Limits::default(),
        mode,
        id: "Dispatch".into(),
    }
}

fn event(sequence: i64, correlation: &str) -> InspectedMessage {
    let mut item = row(sequence, None, 0);
    item.typed_message_id = Some("copy".into());
    item.typed_correlation_id = Some(correlation.into());
    item
}

#[test]
fn trace_orders_later_pages_and_preserves_fanout_ties_and_missing_times() {
    let query = plan(Mode::Trace);
    let bytes = serde_json::to_vec(&query).unwrap();
    let query: Query = serde_json::from_slice(&bytes).unwrap();
    assert!(!format!("{query:?}").contains("Dispatch"));
    let results = query
        .run(
            &never(),
            |probe| {
                let index = probe.index();
                if index == 3 {
                    return Err(Stop::SourceError);
                }
                probe.scan(|page| match page.from {
                    0 => Ok((1..=16)
                        .map(|seq| {
                            event(
                                seq,
                                if seq % 2 == 0 {
                                    "dispatch"
                                } else {
                                    "Dispatch-more"
                                },
                            )
                        })
                        .collect()),
                    17 => {
                        let mut hit = event(17, "Dispatch");
                        if index == 2 {
                            hit.metadata.enqueued_time = Some(datetime!(2024-12-01 00:00 UTC));
                        }
                        let mut unknown = event(18, "Dispatch");
                        unknown.metadata.enqueued_time = None;
                        Ok(vec![hit, unknown])
                    }
                    19 => Ok(vec![]),
                    _ => panic!("wrong cursor"),
                })
            },
            |_| Ok(()),
        )
        .unwrap();
    let order: Vec<_> = results
        .hits
        .iter()
        .map(|h| (h.source, h.sequence.as_str()))
        .collect();
    assert_eq!(
        order,
        [
            (2, "17"),
            (0, "17"),
            (1, "17"),
            (0, "18"),
            (1, "18"),
            (2, "18")
        ]
    );
    assert!(results.hits.iter().all(|h| h.duplicate_message_id));
    assert!(results.hits[1].source_change);
    assert_eq!(results.hits[2].elapsed_ms, Some(0));
    assert_eq!(results.hits[3].elapsed_ms, None);
    assert_eq!(results.report.sources[3].coverage, Coverage::Unavailable);
    let json = serde_json::to_string(&results).unwrap();
    for private in [
        "private-field",
        "Dispatch",
        "private-id",
        "payload",
        "identity",
    ] {
        assert!(!json.contains(private));
    }
}

#[test]
fn message_search_matches_exact_types_across_sources_and_stops_at_budget() {
    for id in [
        PropertyValue::String("42".into()),
        PropertyValue::Ulong(42),
        PropertyValue::Binary(vec![42]),
        PropertyValue::Uuid(Uuid::from_u128(42)),
    ] {
        let mut query = plan(Mode::Message);
        query.id = id.clone();
        query.limits.total = 51;
        let results = query
            .run(
                &never(),
                |probe| {
                    probe.scan(|page| match page.from {
                        0 => Ok((1..=16)
                            .map(|seq| {
                                let mut miss = event(seq, "42");
                                miss.typed_message_id = Some(if id == PropertyValue::Ulong(42) {
                                    "42".into()
                                } else {
                                    PropertyValue::Ulong(42)
                                });
                                miss
                            })
                            .collect()),
                        17 => {
                            let mut hit = event(17, "other");
                            hit.typed_message_id = Some(id.clone());
                            Ok(vec![hit])
                        }
                        _ => Ok(vec![]),
                    })
                },
                |_| Ok(()),
            )
            .unwrap();
        assert_eq!(results.hits.len(), 3);
        assert_eq!(results.hits[2].source, 2);
        assert_eq!(results.report.sources[3].coverage, Coverage::NotStarted);
        assert_eq!(results.report.sources[2].stop, Stop::CountLimit);
    }
}

#[test]
fn invalid_queries_and_cancelled_plans_never_dispatch() {
    let mut query = plan(Mode::Correlation);
    for id in [
        PropertyValue::Int(42),
        PropertyValue::Binary(vec![]),
        "  ".into(),
    ] {
        query.id = id;
        assert!(query.validate().is_err());
    }
    let mut query = plan(Mode::Trace);
    query.targets[0].source.entity = EntityPath::Topic("events".into());
    assert!(query.validate().is_err());
    let (send, cancel) = bounded(1);
    send.send(()).unwrap();
    let results = plan(Mode::Trace)
        .run(&cancel, |_| panic!("cancelled"), |_| Ok(()))
        .unwrap();
    assert!(
        results
            .report
            .sources
            .iter()
            .all(|s| s.stop == Stop::Cancelled)
    );
}

#[test]
fn recheck_rejects_retired_generation_neighbor_and_changed_data_without_mutations() {
    let mut query = plan(Mode::Trace);
    query.targets.truncate(1);
    let route = RouteConnection {
        ns: query.targets[0].profile,
        generation: RequestId(7),
    };
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let handle = BackendHandle::new(tx);
    let worker = std::thread::spawn(move || {
        use sift_core::message::MessageState;
        for attempt in 0..6 {
            let Command::OpenArchive(mut reader) = rx.blocking_recv().unwrap() else {
                panic!("not strict peek")
            };
            assert_eq!(reader.route, route);
            assert!(reader.metadata_only);
            assert_eq!(
                reader.source,
                MessageSource::main(EntityPath::Queue("intake".into()))
            );
            let (page, reply) = reader.requests.blocking_recv().unwrap();
            if attempt != 0 {
                assert_eq!((page.from, page.count), (17, 1));
            }
            let mut hit = event(if attempt == 1 { 18 } else { 17 }, "Dispatch");
            if attempt == 2 {
                hit.data_digest = Some([1; 32]);
            }
            hit.metadata.state = if attempt == 4 {
                MessageState::Deferred
            } else {
                MessageState::Active
            };
            reply
                .send(if attempt == 3 {
                    Ok(vec![])
                } else {
                    Ok(vec![hit])
                })
                .unwrap();
            if attempt == 0 {
                let (_, reply) = reader.requests.blocking_recv().unwrap();
                reply.send(Ok(vec![])).unwrap();
            }
        }
        assert!(rx.blocking_recv().is_none());
    });
    let results = query
        .run(&never(), |probe| probe.peek(&handle, route), |_| Ok(()))
        .unwrap();
    let bounds = Bounds {
        count: 1,
        bytes: 100,
        until: Instant::now() + Duration::from_secs(10),
        cancel: never(),
    };
    let retired = RouteConnection {
        generation: RequestId(8),
        ..route
    };
    assert_eq!(
        results.inspect(0, &handle, retired, &bounds).unwrap_err(),
        InspectError::Read(Stop::SourceError)
    );
    for error in [
        InspectError::Gone,
        InspectError::Changed,
        InspectError::Gone,
        InspectError::Changed,
    ] {
        assert_eq!(
            results.inspect(0, &handle, route, &bounds).unwrap_err(),
            error
        );
    }
    assert_eq!(
        results
            .inspect(0, &handle, route, &bounds)
            .unwrap()
            .correlation,
        Some("Dispatch".into())
    );
    drop(handle);
    worker.join().unwrap();
}
