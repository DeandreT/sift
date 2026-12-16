use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;
use crate::bulk::tests::{SAMPLE, profile};
use crate::bulk::{Limits, Report, review};
use crate::{RequestId, RouteConnection};

mod parallel;

#[derive(Clone, Copy)]
enum Behavior {
    Accept,
    Cancel,
    Timeout,
    Fail,
    Retired,
}

struct Fake {
    calls: Arc<AtomicUsize>,
    cancel: CancellationToken,
    behavior: Behavior,
}

impl Lane for Fake {
    async fn publish(&mut self, path: &EntityPath, _: ServiceBusMessage) -> bool {
        let index = self.calls.fetch_add(1, Ordering::Relaxed);
        if index == 0 {
            assert_eq!(path, &EntityPath::Queue("orders".into()));
        } else {
            assert_eq!(path, &EntityPath::Topic("sample.events".into()));
        }
        match self.behavior {
            Behavior::Cancel => {
                self.cancel.cancel();
                std::future::pending().await
            }
            Behavior::Timeout => std::future::pending().await,
            Behavior::Fail => false,
            Behavior::Accept | Behavior::Retired => true,
        }
    }

    fn close(self) {}
}

async fn send(behavior: Behavior) -> (Report, usize, String) {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("manifest");
    let receipt = dir.path().join("receipt");
    std::fs::write(&path, SAMPLE).expect("manifest");
    let p = profile();
    let route = RouteConnection {
        ns: p.id,
        generation: RequestId(1),
    };
    let limits = Limits {
        timeout_ms: 100,
        ..Limits::default()
    };
    let plan = review(&p, &path, None, limits, None, || false).expect("plan");
    let names = ["orders".into(), "sample.events".into()];
    let (job, monitor) = plan.approve(&p, &names, route, &receipt).expect("approve");
    let calls = Arc::new(AtomicUsize::default());
    let lane = Fake {
        calls: calls.clone(),
        cancel: job.cancel.clone(),
        behavior,
    };
    let retired = CancellationToken::new();
    if matches!(behavior, Behavior::Retired) {
        retired.cancel();
    }
    tokio::task::spawn_blocking(move || coordinate(*job, vec![lane], &retired))
        .await
        .expect("worker");
    let report = monitor.poll().expect("result").expect("complete");
    let journal = std::fs::read_to_string(receipt).expect("receipts");
    (report, calls.load(Ordering::Relaxed), journal)
}

#[tokio::test]
async fn ordered_success_has_durable_intent_then_acceptance_for_each_row() {
    let (report, calls, journal) = send(Behavior::Accept).await;
    assert_eq!((calls, report.sent, report.unknown), (2, 2, 0));
    assert!(!journal.contains("sample order"));
    let rows: Vec<serde_json::Value> = journal
        .lines()
        .map(|line| serde_json::from_str(line).expect("journal"))
        .collect();
    assert_eq!(rows.len(), 6);
    for entry in &rows {
        assert_eq!(entry["profile_id"], profile().id.to_string());
        assert_eq!(entry["environment"], "staging");
        assert_eq!(entry["review"], rows[0]["review"]);
    }
    assert_eq!(rows[0]["status"], "not_started");
    assert_eq!(rows[2]["status"], "unknown");
    assert_eq!(rows[3]["status"], "sent");
    assert_eq!(rows[3]["record"], rows[0]["record"]);
    assert_eq!(rows[5]["record"]["destination"], "topic:sample.events");
}

#[tokio::test]
async fn cancel_timeout_and_failed_send_never_retry_or_start_the_next_row() {
    for behavior in [Behavior::Cancel, Behavior::Timeout, Behavior::Fail] {
        let (report, calls, journal) = send(behavior).await;
        assert_eq!((calls, report.unknown, report.not_started), (1, 1, 1));
        assert_eq!(journal.lines().count(), 3);
    }
    let (report, calls, _) = send(Behavior::Retired).await;
    assert_eq!((calls, report.not_started), (0, 2));
}
