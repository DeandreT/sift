use super::*;
use crate::bulk::Monitor;
use tokio::sync::{mpsc, oneshot};

struct Call {
    lane: usize,
    body: u8,
    path: EntityPath,
    reply: oneshot::Sender<bool>,
}

struct Controlled {
    lane: usize,
    started: mpsc::UnboundedSender<Call>,
    finished: mpsc::UnboundedSender<u8>,
}

impl Lane for Controlled {
    async fn publish(&mut self, path: &EntityPath, message: ServiceBusMessage) -> bool {
        let (reply, rx) = oneshot::channel();
        let body = message.body()[0];
        let call = Call {
            lane: self.lane,
            body,
            path: path.clone(),
            reply,
        };
        assert!(self.started.send(call).is_ok());
        let outcome = rx.await.expect("controlled reply");
        self.finished.send(body).expect("ack");
        outcome
    }

    fn close(self) {}
}

struct Harness {
    monitor: Monitor,
    retired: CancellationToken,
    calls: mpsc::UnboundedReceiver<Call>,
    finished: mpsc::UnboundedReceiver<u8>,
    worker: tokio::task::JoinHandle<()>,
    dir: tempfile::TempDir,
}

#[derive(Clone, Copy)]
enum Interrupt {
    None,
    Cancel,
    Retire,
    WriteFailure,
}

fn launch(count: usize, interrupt: Interrupt) -> Harness {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("manifest");
    let receipt = dir.path().join("journal");
    let mut input = SAMPLE.lines().next().expect("header").to_owned();
    for (index, body) in ["a", "bb", &"c".repeat(700), "dddd", "eeeee"]
        .iter()
        .take(count)
        .enumerate()
    {
        if index == 1 {
            input.push_str("\ninvalid");
        }
        let alias = if index.is_multiple_of(2) {
            "orders"
        } else {
            "events"
        };
        let record = serde_json::json!({"id":index.to_string(),"alias":alias,"body":{"utf8":body}});
        input.push('\n');
        input.push_str(&record.to_string());
    }
    std::fs::write(&path, input).expect("manifest");
    let p = profile();
    let route = RouteConnection {
        ns: p.id,
        generation: RequestId(1),
    };
    let limits = Limits {
        workers: count.min(2),
        independent: true,
        in_flight: 1100,
        ..Limits::default()
    };
    let plan = review(&p, &path, None, limits, None, || false).expect("plan");
    assert_eq!(
        plan.rows().iter().filter(|r| r.error.is_none()).count(),
        count
    );
    if count == 5 {
        let rows = plan.rows();
        assert!(rows[0].bytes + rows[2].bytes <= limits.in_flight);
        assert!(rows[3].bytes + rows[4].bytes > limits.in_flight);
    }
    let names = ["orders".into(), "sample.events".into()];
    let (mut job, monitor) = plan
        .approve(&p, &names[..limits.workers], route, &receipt)
        .expect("approval");
    match interrupt {
        Interrupt::Cancel => job.after_intent = Some(|job, _| job.cancel.cancel()),
        Interrupt::Retire => job.after_intent = Some(|_, retired| retired.cancel()),
        Interrupt::WriteFailure => job.break_journal(&receipt),
        Interrupt::None => {}
    }
    let (started, calls) = mpsc::unbounded_channel();
    let (done, finished) = mpsc::unbounded_channel();
    let lanes = (0..limits.workers)
        .map(|lane| Controlled {
            lane,
            started: started.clone(),
            finished: done.clone(),
        })
        .collect();
    let retired = CancellationToken::new();
    let token = retired.clone();
    let worker = tokio::task::spawn_blocking(move || coordinate(*job, lanes, &token));
    Harness {
        monitor,
        retired,
        calls,
        finished,
        worker,
        dir,
    }
}

impl Harness {
    async fn next(&mut self) -> Call {
        let call = self.calls.recv().await.expect("publish");
        let expected = match call.body {
            b'a' | b'c' | b'e' => EntityPath::Queue("orders".into()),
            _ => EntityPath::Topic("sample.events".into()),
        };
        assert_eq!(call.path, expected);
        call
    }

    async fn pair(&mut self) -> [Call; 2] {
        let mut calls = [self.next().await, self.next().await];
        calls.sort_by_key(|c| c.body);
        assert_ne!(calls[0].lane, calls[1].lane);
        calls
    }

    async fn answer(&mut self, call: Call, accepted: bool) {
        call.reply.send(accepted).expect("reply");
        assert_eq!(self.finished.recv().await, Some(call.body));
    }

    async fn report(self) -> Report {
        self.check_receipts(&[]).await
    }

    async fn check_receipts(mut self, expected: &[(u64, &str)]) -> Report {
        self.worker.await.expect("worker");
        assert!(
            self.calls.recv().await.is_none(),
            "unexpected additional send"
        );
        let report = self.monitor.poll().expect("monitor").expect("complete");
        let text = std::fs::read_to_string(self.dir.path().join("journal")).expect("journal");
        let mut final_states = std::collections::BTreeMap::new();
        for line in text.lines() {
            let row: serde_json::Value = serde_json::from_str(line).expect("record");
            final_states.insert(
                row["record"]["line"].as_u64().expect("line"),
                row["status"].clone(),
            );
        }
        let total = |state: &str| {
            final_states
                .values()
                .filter(|v| v.as_str() == Some(state))
                .count()
        };
        assert_eq!(total("unknown"), report.unknown);
        assert_eq!(total("not_started"), report.not_started);
        assert_eq!(total("sent"), report.sent);
        assert_eq!(total("rejected"), report.rejected);
        for &(line, status) in expected {
            assert_eq!(final_states[&line], status, "source line {line}");
        }
        report
    }
}

#[tokio::test]
async fn uneven_frames_overlap_reuse_lanes_and_finish_out_of_order() {
    let mut harness = launch(5, Interrupt::None);
    let [first, second] = harness.pair().await;
    assert_eq!([first.body, second.body], *b"ab");
    harness.answer(second, true).await;
    harness.answer(first, true).await;
    let large = harness.next().await;
    assert_eq!(large.body, b'c');
    harness.answer(large, true).await;
    let [fourth, fifth] = harness.pair().await;
    assert_eq!([fourth.body, fifth.body], *b"de");
    harness.answer(fifth, true).await;
    harness.answer(fourth, true).await;
    let report = harness.report().await;
    assert_eq!((report.sent, report.rejected, report.reason), (5, 1, None));
}

#[tokio::test]
async fn partial_wave_drains_without_starting_the_next_wave() {
    let mut h = launch(5, Interrupt::None);
    let [a, b] = h.pair().await;
    h.answer(b, false).await;
    h.answer(a, true).await;
    let report = h
        .check_receipts(&[
            (2, "sent"),
            (3, "rejected"),
            (4, "unknown"),
            (5, "not_started"),
            (6, "not_started"),
            (7, "not_started"),
        ])
        .await;
    assert_eq!(report.reason, Some(StopReason::Unknown));
    assert_eq!((report.sent, report.unknown, report.not_started), (1, 1, 3));
}

#[tokio::test]
async fn final_wave_interrupted_after_intent_before_dispatch_is_not_success() {
    for count in [1, 2] {
        for (interrupt, reason) in [
            (Interrupt::Cancel, StopReason::Cancelled),
            (Interrupt::Retire, StopReason::Retired),
            (Interrupt::WriteFailure, StopReason::Journal),
        ] {
            let report = launch(count, interrupt).report().await;
            assert_eq!(report.reason, Some(reason));
            assert_eq!(
                (report.sent, report.unknown, report.not_started),
                (0, 0, count)
            );
        }
    }
}

#[tokio::test]
async fn final_wave_interrupted_after_publish_started_is_unknown() {
    for count in [1, 2] {
        for retire in [true, false] {
            let mut h = launch(count, Interrupt::None);
            let mut pending = Vec::new();
            for _ in 0..count {
                pending.push(h.next().await);
            }
            if retire {
                h.retired.cancel();
            } else {
                h.monitor.cancel();
            }
            let report = h.report().await;
            assert_eq!(report.reason, Some(StopReason::Unknown));
            assert_eq!(report.unknown, count);
            drop(pending);
        }
    }
}
