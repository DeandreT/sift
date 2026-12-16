use super::*;
use sift_core::config::ProfileEnvironment;

pub(crate) const SAMPLE: &str = include_str!("../../../../docs/examples/advanced-bulk.jsonl");

pub(crate) fn profile() -> NamespaceProfile {
    let mut profile = NamespaceProfile::new_connection_string("sample".into());
    profile.environment = Some(ProfileEnvironment::Staging);
    profile.id = Uuid::parse_str("00000000-0000-4000-8000-000000000001").expect("id");
    profile
}

mod manifest;

fn header() -> &'static str {
    SAMPLE.lines().next().expect("header")
}

#[test]
fn ten_thousand_records_stream_through_one_frame_at_a_time() {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("job");
    let mut file = std::io::BufWriter::new(File::create(&path).expect("file"));
    writeln!(file, "{}", header()).expect("header");
    for id in 0..10_000 {
        writeln!(
            file,
            r#"{{"id":"{id}","alias":"orders","body":{{"utf8":"row {id}"}}}}"#
        )
        .expect("row");
    }
    drop(file);
    let limits = Limits {
        in_flight: 512,
        ..Limits::default()
    };
    let mut plan = review(&profile(), &path, None, limits, None, || false).expect("review");
    assert_eq!(plan.groups()[0].count, 10_000);
    for index in 0..10_000 {
        assert!(plan.rows()[index].bytes <= limits.in_flight);
        let message = plan.thaw(index).expect("frame");
        assert_eq!(message.body, format!("row {index}"));
        assert_eq!(message.message_id, message.correlation_id);
    }
    let short = Limits {
        records: 9999,
        ..limits
    };
    assert!(review(&profile(), &path, None, short, None, || false).is_err());
}

#[test]
fn changed_file_or_profile_cannot_replace_a_frozen_message() {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("manifest");
    let body = dir.path().join("sample.bin");
    let input = SAMPLE.replace(r#""base64":"AP8=""#, r#""file":"sample.bin""#);
    std::fs::write(&path, input).expect("manifest");
    std::fs::write(&body, [0, 255]).expect("body");
    let read = |p: &NamespaceProfile, token: Option<&str>| {
        review(p, &path, Some(dir.path()), Limits::default(), token, || {
            false
        })
    };
    let mut p = profile();
    let mut plan = read(&p, None).expect("review");
    let same = read(&p, Some(plan.token())).expect("reproduce");
    assert_eq!(same.rows()[1].message_id, plan.rows()[1].message_id);
    p.name.push('!');
    assert!(read(&p, Some(plan.token())).is_err());
    std::fs::write(&body, b"changed").expect("edit");
    assert!(read(&profile(), Some(plan.token())).is_err());
    let first = plan.thaw(0).expect("first");
    assert_eq!(first.application_properties[0].1, PropertyValue::Int(2));
    assert_eq!(plan.thaw(1).expect("binary").payload(), [0, 255]);
    plan.issued -= 1801;
    assert!(
        plan.confirm(&profile(), &["orders".into(), "sample.events".into()])
            .is_err()
    );
}

#[test]
fn rejection_is_explicit_and_does_not_consume_neighbors() {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("manifest");
    let input = format!(
        r#"{SAMPLE}bad
{{"id":"one","alias":"orders","body":{{"utf8":"duplicate"}}}}
{{"id":"three","alias":"orders","body":{{"file":"../escape"}}}}
{{"id":"four","alias":"orders","body":{{"utf8":"x"}},"sha256":"bad"}}
{{"id":"five","alias":"unknown","body":{{"utf8":"x"}}}}
{{"id":"six","alias":"orders","body":{{"utf8":"last"}}}}"#
    );
    std::fs::write(&path, input).expect("manifest");
    for independent in [false, true] {
        let limits = Limits {
            independent,
            ..Limits::default()
        };
        let plan =
            review(&profile(), &path, Some(dir.path()), limits, None, || false).expect("plan");
        assert_eq!(plan.ready(), independent);
        let errors: Vec<_> = plan.rows().iter().filter_map(|r| r.error).collect();
        assert_eq!(
            errors,
            [
                "invalid_record",
                "duplicate_id",
                "invalid_file",
                "hash_mismatch",
                "unknown_alias"
            ]
        );
        assert_eq!(plan.groups()[0].count, 2);
        assert_eq!(plan.rows()[7].id.as_deref(), Some("six"));
    }
}

#[test]
fn scope_confirmation_and_frame_integrity_are_independent_gates() {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("manifest");
    std::fs::write(&path, SAMPLE).expect("manifest");
    let mut p = profile();
    let mut plan = review(&p, &path, None, Limits::default(), None, || false).expect("review");
    assert!(
        plan.confirm(&p, &["orders".into(), "wrong".into()])
            .is_err()
    );
    plan.spool.write_all(b"!").expect("change frame");
    plan.spool.rewind().expect("rewind");
    assert!(plan.thaw(0).is_err());
    p.data_scope = Some(Destination::Queue("orders".into()).scope());
    let plan = review(&p, &path, None, Limits::default(), None, || false).expect("review");
    assert_eq!(plan.rows()[1].error, Some("outside_scope"));
    assert!(!plan.ready());
}

#[test]
fn file_links_are_not_authorized_payloads() {
    let dir = tempfile::tempdir().expect("dir");
    let root = files::Root::open(dir.path()).expect("root");
    let path = dir.path().join("payload");
    std::fs::write(&path, b"sample").expect("file");
    assert_eq!(
        root.read("payload", 6).as_deref(),
        Some(b"sample".as_slice())
    );
    assert_eq!(root.read("payload", 5), None);
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&path, dir.path().join("link")).expect("symlink");
        assert_eq!(root.read("link", 99), None);
    }
    std::fs::hard_link(&path, dir.path().join("other")).expect("hard link");
    assert_eq!(root.read("other", 99), None);
}
