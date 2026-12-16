use super::*;
use crate::StreamFailure;

fn fixture(name: &str) -> Target {
    let id = "00000000-0000-4000-8000-000000000001";
    let spec = format!("{id}@sample.servicebus.windows.net/queue/{name}");
    target(&spec).expect("valid fixture")
}

fn interrupted(kind: ErrorKind, blocked: bool) -> StreamFailure {
    StreamFailure {
        error: Failure::new(kind, "Synthetic interruption"),
        blocked,
    }
}

#[test]
fn final_notification_failure_preserves_completed_coverage_and_exit_status() {
    for kind in [ErrorKind::Cancelled, ErrorKind::Timeout] {
        let stop = output_stop(kind).expect("terminal reason");
        let report = investigation::investigate(
            vec![fixture("events")],
            Limits::default(),
            &crossbeam_channel::never(),
            |_| Ok(Stop::EmptyPage),
            |update| {
                if update.finished.is_some() {
                    return Err(stop);
                }
                Ok(())
            },
        )
        .expect("report");
        assert_eq!(report.sources[0].coverage, Coverage::Empty);
        assert_eq!(report.progress_stop, Some(stop));
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("result.json");
        let result = finalize(&report, Some(&path), Some(interrupted(kind, false)));
        let error = result.ok().flatten().expect("nonzero exit");
        assert_eq!(error.kind.exit(), kind.exit());
        assert!(path.exists());
        let collision = finalize(&report, Some(&path), None);
        assert!(collision.ok().flatten().is_some());
    }
}

#[test]
fn broken_or_blocked_progress_exports_earlier_findings_before_exit() {
    for blocked in [false, true] {
        let kind = if blocked {
            ErrorKind::Timeout
        } else {
            ErrorKind::Failed
        };
        let stop = output_stop(kind).unwrap_or(Stop::OutputError);
        let report = investigation::investigate(
            vec![fixture("first"), fixture("second"), fixture("last")],
            Limits::default(),
            &crossbeam_channel::never(),
            |probe| {
                probe.broker_count(Some(12));
                Ok(Stop::EmptyPage)
            },
            |update| {
                if update.index == 1 {
                    return Err(stop);
                }
                Ok(())
            },
        )
        .expect("report");
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("result.json");
        let stream = finalize(&report, Some(&path), Some(interrupted(kind, blocked)))
            .expect_err("defer terminal stream failure");
        assert_eq!(stream.blocked, blocked);
        assert_eq!(stream.error.kind.exit(), kind.exit());
        let bytes = std::fs::read(path).expect("published before stream exit");
        let saved: Value = serde_json::from_slice(&bytes).expect("report");
        assert_eq!(saved["sources"][0]["target"]["broker_count"], 12);
        assert_eq!(saved["sources"][0]["coverage"], "empty");
        assert_eq!(saved["sources"][2]["coverage"], "not_started");
        assert_eq!(saved["progress_stop"], json!(stop));
    }
}
