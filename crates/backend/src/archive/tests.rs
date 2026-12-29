use std::time::{Duration, Instant};

use crossbeam_channel::{bounded, never};
use serde_json::Value;
use sift_core::message::PropertyValue;
use tempfile::tempdir;

use super::*;
use crate::{BackendHandle, Command, EntityPath, RequestId, RouteConnection};

fn source(format: Format) -> Source {
    Source {
        profile: Uuid::nil(),
        namespace_host: "sample.servicebus.windows.net".into(),
        source: MessageSource::dead_letter(EntityPath::Queue("events".into())),
        scope: Scope::Peek,
        start: 1,
        format,
    }
}

fn bounds() -> Bounds {
    Bounds {
        count: 1000,
        bytes: 1024 * 1024,
        until: Instant::now() + Duration::from_secs(120),
        cancel: never(),
    }
}

fn payload(sequence: i64) -> Vec<u8> {
    match sequence % 4 {
        0 => vec![],
        1 => vec![0, 255, 128],
        // A gzip member containing the empty string.
        2 => vec![
            31, 139, 8, 0, 0, 0, 0, 0, 0, 3, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ],
        _ => b"{ \"value\":1 }\n".to_vec(),
    }
}

fn row(sequence: i64) -> InspectedMessage {
    let mut message = crate::demo::sample_message(sequence, "events", true);
    message.application_properties = vec![("attempt".into(), PropertyValue::Int(3))];
    message.message_id = Some("../../same:name".into());
    message.body = sift_core::body::decode(payload(sequence));
    message.lock_token = Some("never-copy-lock".into());
    message.broker_ids = Some(Box::new(sift_core::message::BrokerIds {
        message: Some(PropertyValue::Binary(vec![255, 0])),
        correlation: Some(PropertyValue::Ulong(u64::MAX)),
        data_sections: 1,
    }));
    loaded(message).expect("original bytes")
}

fn short_page(page: Page) -> Rows {
    if !(1..=reader::PAGE_SIZE).contains(&page.count) {
        return Err(Stop::InvalidPage);
    }
    Ok((page.from..=513)
        .take(page.count.min(7) as usize)
        .map(row)
        .collect())
}

fn verify(root: &Path, progress: Progress, format: Format) {
    let mut expected = 1;
    for index in 1..=progress.pages {
        let checkpoint: Checkpoint = read_json(&root.join(checkpoint_name(index))).expect("page");
        let folder = root.join(checkpoint.segment.to_string());
        let lines = match format {
            Format::Pairs => String::new(),
            Format::Jsonl => fs::read_to_string(folder.join("messages.jsonl")).expect("jsonl"),
        };
        let mut lines = lines.lines();
        for seq in checkpoint.sequences {
            assert_eq!(seq, expected);
            expected += 1;
            let (record, bytes): (Value, Vec<_>) = match format {
                Format::Pairs => (
                    read_json(&folder.join(format!("{seq}.json"))).expect("sidecar"),
                    fs::read(folder.join(format!("{seq}.bin"))).expect("original"),
                ),
                Format::Jsonl => {
                    let record: Value = serde_json::from_str(lines.next().expect("line"))
                        .expect("structured record");
                    let data = record["body_base64"].as_str().expect("base64");
                    let bytes = STANDARD.decode(data).expect("data");
                    (record, bytes)
                }
            };
            assert_eq!(bytes, payload(seq));
            assert_eq!(record["sha256"], format!("{:x}", Sha256::digest(&bytes)));
            assert_eq!(record["sequence"], seq);
            assert_eq!(record["source"]["source"]["sub_queue"], "DeadLetter");
            assert_eq!(record["typed_correlation_id"]["value"], u64::MAX);
            assert_eq!(record["application_properties"][0][1]["type"], "int");
            assert_eq!(record["dead_letter"]["source"], "events");
            assert!(!record.to_string().contains("never-copy-lock"));
        }
        assert!(lines.next().is_none());
    }
    assert_eq!(expected, 514);
}

#[test]
fn short_pages_interruption_and_resume_preserve_all_513_hashes_in_both_formats() {
    for format in [Format::Pairs, Format::Jsonl] {
        let temp = tempdir().expect("folder");
        let root = temp.path().join("capture");
        let (cancel, rx) = bounded(1);
        let mut limits = bounds();
        limits.cancel = rx;
        let partial = capture(&root, source(format), false, &limits, short_page, |p| {
            if p.pages == 3 {
                cancel.send(()).expect("cancel");
            }
            Ok(())
        })
        .expect("partial manifest");
        assert_eq!(partial.stop, Stop::Cancelled);
        assert_eq!(partial.progress.next, Some(22));
        let report = capture(&root, source(format), true, &bounds(), short_page, |_| {
            Ok(())
        })
        .expect("resume");
        assert_eq!(report.stop, Stop::EmptyPage);
        assert_eq!(report.progress.messages, 513);
        verify(&root, report.progress, format);
        assert_eq!(temp.path().read_dir().expect("entries").count(), 1);
    }
}

#[test]
fn failures_never_publish_an_unfinished_segment_or_clobber_an_existing_file() {
    let temp = tempdir().expect("folder");
    let root = temp.path().join("capture");
    let source = source(Format::Jsonl);
    let limits = bounds();
    let run = |source, resume| capture(&root, source, resume, &limits, short_page, |_| Ok(()));
    let report = capture(
        &root,
        source.clone(),
        false,
        &limits,
        |page| {
            if page.from == 1 {
                short_page(page)
            } else {
                // Deterministic output failure at the commit boundary.
                fs::write(root.join(checkpoint_name(2)), b"occupied").expect("collision");
                short_page(page)
            }
        },
        |_| Ok(()),
    )
    .expect("failure manifest");
    assert_eq!(report.stop, Stop::OutputError);
    assert_eq!(report.progress.messages, 7);
    assert_eq!(report.progress.next, Some(8));
    assert_eq!(
        fs::read(root.join(checkpoint_name(2))).expect("file"),
        b"occupied"
    );
    assert_eq!(run(source.clone(), false).unwrap_err(), Stop::OutputError);
    assert_eq!(
        run(source.clone(), true).unwrap_err(),
        Stop::InvalidCheckpoint
    );
    fs::remove_file(root.join(checkpoint_name(2))).expect("fixture");
    let mut wrong = source.clone();
    wrong.source = MessageSource::main(wrong.source.entity);
    assert_eq!(run(wrong, true).unwrap_err(), Stop::InvalidCheckpoint);
    let mut wrong = source.clone();
    wrong.profile = Uuid::new_v4();
    assert_eq!(run(wrong, true).unwrap_err(), Stop::InvalidCheckpoint);
    let report = run(source, true).expect("resumed");
    verify(&root, report.progress, Format::Jsonl);
}

#[test]
fn resume_requires_the_same_verified_host_even_with_the_same_profile_and_short_name() {
    let temp = tempdir().expect("folder");
    let root = temp.path().join("archive");
    let mut limits = bounds();
    limits.count = 1;
    let mut target = source(Format::Jsonl);
    let original = target.clone();
    let first = capture(&root, original, false, &limits, short_page, |_| Ok(()));
    assert_eq!(first.expect("saved").progress.next, Some(2));
    for host in [
        "sample.servicebus.usgovcloudapi.net",
        "sample.servicebus.chinacloudapi.cn",
        "sample",
        "",
        "https://sample.servicebus.windows.net/",
        "sample.servicebus.windows.net/path",
    ] {
        target.namespace_host = host.into();
        let result = capture(
            &root,
            target.clone(),
            true,
            &limits,
            |_| panic!("read with unverified or conflicting host"),
            |_| panic!("progress before host check"),
        );
        assert!(matches!(
            result,
            Err(Stop::SourceError | Stop::InvalidCheckpoint)
        ));
        assert!(!root.join(checkpoint_name(2)).exists());
    }
    target.namespace_host = namespace_host("SAMPLE.ServiceBus.Windows.Net").expect("host");
    let resumed = capture(&root, target, true, &limits, short_page, |_| Ok(()));
    assert_eq!(resumed.expect("same-host reconnect").progress.next, Some(3));
}

#[test]
fn resume_validates_all_evidence_before_reading_or_appending() {
    for format in [Format::Pairs, Format::Jsonl] {
        let temp = tempdir().expect("folder");
        let root = temp.path().join("capture");
        let mut limits = bounds();
        limits.count = 14;
        capture(
            &root,
            source(format),
            false,
            &limits,
            short_page,
            |_| Ok(()),
        )
        .expect("two segments");
        let first = root.join(checkpoint_name(1));
        let second = root.join(checkpoint_name(2));
        let a: Checkpoint = read_json(&first).expect("first");
        let mut b: Checkpoint = read_json(&second).expect("second");
        let left = root.join(a.segment.to_string());
        let right = root.join(b.segment.to_string());
        let reject = || {
            let result = capture(
                &root,
                source(format),
                true,
                &limits,
                |_| panic!("read before verification"),
                |_| panic!("progress before verification"),
            );
            assert_eq!(result.unwrap_err(), Stop::InvalidCheckpoint);
            assert!(!root.join(checkpoint_name(3)).exists());
        };
        let names = match format {
            Format::Pairs => vec![("1.bin", "10.bin"), ("1.json", "10.json")],
            Format::Jsonl => vec![("messages.jsonl", "messages.jsonl")],
        };
        for (name, other) in names {
            let path = left.join(name);
            let saved = fs::read(&path).expect("original");
            let mut altered = saved.clone();
            altered[0] ^= 1;
            fs::write(&path, altered).expect("same length corruption");
            reject();
            fs::write(&path, &saved[..saved.len() - 1]).expect("truncated");
            reject();
            fs::write(&path, []).expect("empty");
            reject();
            fs::copy(right.join(other), &path).expect("swapped");
            reject();
            fs::remove_file(&path).expect("missing");
            reject();
            fs::write(&path, saved).expect("restore");
        }
        let saved = fs::read(&second).expect("checkpoint");
        b.after.body_bytes += 1;
        fs::write(&second, serde_json::to_vec(&b).expect("json")).expect("wrong total");
        reject();
        b.after.body_bytes -= 1;
        b.segment = a.segment;
        fs::write(&second, serde_json::to_vec(&b).expect("json")).expect("reuse");
        reject();
        fs::remove_file(&second).expect("missing tail");
        reject();
        fs::write(&second, saved).expect("restore checkpoint");
        let report = capture(&root, source(format), true, &limits, short_page, |_| Ok(()))
            .expect("restored evidence");
        assert_eq!(report.progress.messages, 28);
    }
}

#[test]
fn disk_full_and_permission_denial_stop_the_record_writer() {
    struct FailedDisk(std::io::ErrorKind);
    impl Write for FailedDisk {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(self.0.into())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let temp = tempdir().expect("folder");
    for error in [
        std::io::ErrorKind::StorageFull,
        std::io::ErrorKind::PermissionDenied,
    ] {
        let header = Header {
            version: 1,
            id: Uuid::nil(),
            source: source(Format::Jsonl),
        };
        let result = write_row(
            temp.path(),
            Some(&mut FailedDisk(error)),
            &header,
            Uuid::nil(),
            &row(1),
        );
        assert!(matches!(result, Err(Stop::OutputError)));
    }
}

#[test]
fn hard_limits_and_inaccessible_source_are_distinct_from_end_of_range() {
    let mut limits = bounds();
    limits.count = 1;
    let scan = |bounds: &Bounds| reader::scan(bounds, Some(1), short_page, |_, _| Ok(()));
    assert_eq!(scan(&limits), Ok(Stop::CountLimit));
    limits.count = 10;
    limits.bytes = 3;
    let mut saved = 0;
    let stop = reader::scan(&limits, Some(1), short_page, |rows, bytes| {
        assert_eq!(bytes, 3);
        saved += rows.len();
        Ok(())
    });
    assert_eq!(stop, Ok(Stop::ByteLimit));
    assert_eq!(saved, 1);
    limits.until = Instant::now();
    assert_eq!(scan(&limits), Err(Stop::TimeLimit));
    let limits = bounds();
    for error in [Stop::SourceError, Stop::UnsupportedBody] {
        let result = reader::scan(&limits, Some(1), |_| Err(error), |_, _| unreachable!());
        assert_eq!(result, Err(error));
    }
    let mut preview = crate::demo::sample_message(1, "events", false);
    preview.body = DecodedBody::amqp_value("preview".to_owned());
    assert_eq!(loaded(preview).unwrap_err(), Stop::UnsupportedBody);
    let max = reader::scan(
        &limits,
        Some(i64::MAX),
        |page| Ok(vec![row(page.from)]),
        |_, _| Ok(()),
    );
    assert_eq!(max, Ok(Stop::SequenceEnd));
    let duplicate = reader::scan(
        &limits,
        Some(1),
        |_| Ok(vec![row(2), row(2)]),
        |_, _| unreachable!(),
    );
    assert_eq!(duplicate, Err(Stop::InvalidPage));
}

#[test]
fn archive_unsupported_body_retains_the_same_checkpoint_across_page_splits() {
    for width in 1..=4 {
        let temp = tempdir().expect("folder");
        let root = temp.path().join("archive");
        let report = capture(
            &root,
            source(Format::Pairs),
            false,
            &bounds(),
            |page| {
                let mut rows = Vec::new();
                for seq in (page.from..=4).take(width) {
                    let mut item = row(seq);
                    if seq == 3 {
                        item.body = InspectedBody::Value;
                    }
                    rows.push(item);
                }
                Ok(rows)
            },
            |_| Ok(()),
        )
        .expect("partial");
        assert_eq!(report.stop, Stop::UnsupportedBody);
        assert_eq!(report.progress.messages, 2);
        let bytes = (payload(1).len() + payload(2).len()) as u64;
        assert_eq!(report.progress.body_bytes, bytes);
        assert_eq!(report.progress.next, Some(3));
    }
}

#[test]
fn archive_invalid_page_does_not_advance_checkpoint() {
    let temp = tempdir().expect("folder");
    let root = temp.path().join("archive");
    let report = capture(
        &root,
        source(Format::Pairs),
        false,
        &bounds(),
        |page| match page.from {
            1 => Ok(vec![row(1)]),
            _ => Err(Stop::InvalidPage),
        },
        |_| Ok(()),
    )
    .expect("partial");
    assert_eq!(report.stop, Stop::InvalidPage);
    assert_eq!(report.progress.next, Some(2));
    assert!(!root.join(checkpoint_name(2)).exists());
}

#[test]
fn archive_only_issues_inspection_commands_and_pins_the_generation() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let handle = BackendHandle::new(tx);
    let route = RouteConnection {
        ns: Uuid::nil(),
        generation: RequestId(123),
    };
    let source = source(Format::Jsonl);
    let target = source.source.clone();
    let worker = std::thread::spawn(move || {
        let Command::OpenArchive(mut session) = rx.blocking_recv().expect("inspection") else {
            panic!("unexpected broker command");
        };
        assert_eq!(session.route.generation, route.generation);
        assert_eq!(session.route.ns, route.ns);
        assert_eq!(session.source, target);
        for expected in [1, 2] {
            let (page, reply) = session.requests.blocking_recv().expect("page");
            assert_eq!(page.from, expected);
            let rows = if expected == 1 { vec![row(1)] } else { vec![] };
            reply.send(Ok(rows)).expect("reply");
        }
        assert!(rx.blocking_recv().is_none());
    });
    let temp = tempdir().expect("folder");
    let limits = bounds();
    let report = capture(
        &temp.path().join("archive"),
        source.clone(),
        false,
        &limits,
        reader::peeker(&handle, route, &source, &limits),
        |_| Ok(()),
    )
    .expect("archive");
    drop(handle);
    worker.join().expect("only inspection");
    assert_eq!(report.progress.messages, 1);
    assert_eq!(report.stop, Stop::EmptyPage);
}
