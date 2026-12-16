use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::json;
use sift_backend::Command;
use sift_backend::bulk::{Limits, review};

use crate::driver::{self, Connection, Deadline, WriteCredential};
use crate::output::{ErrorKind, Failure, Outcome};
use crate::profile;

#[derive(Debug, clap::Args)]
pub struct Bulk {
    #[arg(long)]
    profile: String,
    #[arg(long)]
    manifest: PathBuf,
    /// Authorize direct files in this dedicated payload directory only.
    #[arg(long)]
    root: Option<PathBuf>,
    #[arg(long, default_value_t = 10_000)]
    max_records: usize,
    #[arg(long, default_value_t = 262_144)]
    max_bytes: usize,
    #[arg(long, default_value_t = 1_048_576)]
    in_flight_bytes: usize,
    /// More than one worker allows reordering.
    #[arg(long, default_value_t = 1)]
    workers: usize,
    #[arg(long, default_value_t = 15_000)]
    send_timeout_ms: u64,
    /// Explicitly allow valid neighbors of rejected rows to be sent.
    #[arg(long)]
    independent: bool,
    /// Review token from the offline preview.
    #[arg(long)]
    review: Option<String>,
    /// Repeat once per group in review order, using the exact entity name.
    #[arg(long)]
    confirm_destination: Vec<String>,
    /// New append-only receipt journal. Required to apply.
    #[arg(long)]
    receipts: Option<PathBuf>,
    #[arg(long)]
    apply: bool,
}

fn invalid(message: &'static str) -> Failure {
    Failure::new(ErrorKind::InvalidInput, message)
}

pub fn run(args: &Bulk, timeout: Duration) -> Outcome {
    execute(args, timeout).unwrap_or_else(Outcome::from)
}

fn execute(args: &Bulk, timeout: Duration) -> Result<Outcome, Failure> {
    if args.apply && (args.review.is_none() || args.receipts.is_none()) {
        return Err(invalid(
            "Apply requires --review and a new --receipts path.",
        ));
    }
    let config = profile::load()?;
    let saved = profile::select(&config, &args.profile)?;
    let limits = Limits {
        records: args.max_records,
        bytes: args.max_bytes,
        in_flight: args.in_flight_bytes,
        workers: args.workers,
        timeout_ms: args.send_timeout_ms,
        independent: args.independent,
    };
    let mut deadline = Deadline::new(timeout)?;
    let plan = review(
        saved,
        &args.manifest,
        args.root.as_deref(),
        limits,
        args.review.as_deref(),
        || !deadline.cancelled.is_empty(),
    )
    .map_err(invalid)?;
    if !args.apply {
        let mut items = vec![json!({
            "effect":"preview", "profile":profile::summary(saved), "review":plan.token(),
            "limits":limits, "ordered":limits.workers == 1, "groups":plan.groups(),
            "records":plan.rows().len(), "ready":plan.ready(),
        })];
        items.extend(plan.rows().iter().map(|row| json!(row)));
        let error = (!plan.ready()).then(|| invalid("No eligible job. Review the row errors."));
        return Ok(Outcome { items, error });
    }
    plan.confirm(saved, &args.confirm_destination)
        .map_err(invalid)?;
    deadline.until = Instant::now() + timeout;
    let (secret, scope) = driver::credential(&deadline, saved.clone(), WriteCredential::Saved)?;
    driver::check_write_targets(scope.as_ref(), &plan.targets().collect::<Vec<_>>())?;
    let connection = Connection::open_write(
        saved.clone(),
        secret,
        config.retry,
        &deadline,
        scope.as_ref(),
    )?;
    let receipts = args
        .receipts
        .as_deref()
        .ok_or_else(|| invalid("Missing receipts."))?;
    let (job, monitor) = plan
        .approve(
            saved,
            &args.confirm_destination,
            connection.route(),
            receipts,
        )
        .map_err(invalid)?;
    if !deadline.cancelled.is_empty() {
        return Err(Failure::cancelled());
    }
    if !connection.handle.try_send(Command::AdvancedBulk(job)) {
        return Err(driver::stopped());
    }
    loop {
        if deadline
            .cancelled
            .recv_timeout(Duration::from_millis(50))
            .is_ok()
        {
            monitor.cancel();
        }
        if let Some(report) = monitor
            .poll()
            .map_err(|reason| Failure::new(ErrorKind::PartialOrUnknown, reason))?
        {
            let items = vec![json!({"applied":report.sent > 0, "report":report})];
            let error = report.detail.map(|reason| {
                let kind = if report.sent + report.unknown > 0 {
                    ErrorKind::PartialOrUnknown
                } else {
                    ErrorKind::Failed
                };
                Failure::new(kind, reason)
            });
            return Ok(Outcome { items, error });
        }
    }
}
