//! Explicit target plan and safe console projection for the dashboard sweep.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use clap::Args;
use serde_json::{Value, json};
use sift_backend::archive::namespace_host;
use sift_backend::archive::reader::Stop;
use sift_backend::investigation::{self, Coverage, Limits, Probe, Report, Target};
use sift_backend::{EntityInfo, MessageSource};
use sift_core::connection::DataScope;

use crate::args::Output;
use crate::driver::{self, Connection, Deadline};
use crate::output::{ErrorKind, Failure, Outcome};

const COMMAND: &str = "namespace.investigate";

#[derive(Debug, Args)]
pub struct Options {
    #[command(flatten)]
    save: crate::saved::Destination,
    /// Repeat `PROFILE_UUID@HOST/queue/NAME` or `PROFILE_UUID@HOST/sub/TOPIC/SUBSCRIPTION`.
    #[arg(long, required = true)]
    source: Vec<String>,
    /// Execute the read-only sweep. Without this flag only preview the targets.
    #[arg(long)]
    scan: bool,
    #[arg(long, default_value_t = 100)]
    per_source: u32,
    #[arg(long, default_value_t = 500)]
    limit: u32,
    #[arg(long, default_value_t = 8_388_608)]
    source_bytes: u64,
    #[arg(long, default_value_t = 33_554_432)]
    max_bytes: u64,
    #[arg(long, default_value_t = 5000)]
    source_ms: u64,
    /// Also group by this exact application property name.
    #[arg(long)]
    property: Option<String>,
    /// Include potentially sensitive reason and property labels in stdout.
    #[arg(long, requires = "scan")]
    include_labels: bool,
    /// New private JSON file including labels, sequences and description samples.
    #[arg(long, requires = "scan")]
    out: Option<PathBuf>,
}

pub(crate) fn target(spec: &str) -> Option<Target> {
    let (id, path) = spec.split_once('@')?;
    let (host, path) = path.split_once('/')?;
    let (kind, path) = path.split_once('/')?;
    let scope = match kind {
        "queue" => DataScope::Queue { name: path.into() },
        "sub" => {
            let (topic, name) = path.rsplit_once('/')?;
            DataScope::Subscription {
                topic: topic.into(),
                name: name.into(),
            }
        }
        _ => return None,
    };
    scope.validate().ok()?;
    Some(Target {
        profile: id.parse().ok()?,
        host: namespace_host(host)?,
        source: MessageSource::dead_letter(scope.into()),
        broker_count: None,
    })
}

pub(crate) fn output_stop(kind: ErrorKind) -> Option<Stop> {
    match kind {
        ErrorKind::Cancelled => Some(Stop::Cancelled),
        ErrorKind::Timeout => Some(Stop::TimeLimit),
        _ => None,
    }
}

fn inspect(probe: &mut Probe<'_>, overall: &Deadline) -> Result<Stop, Stop> {
    let stop = |error: Failure| output_stop(error.kind).unwrap_or(Stop::SourceError);
    let mut deadline = overall.with_input(&crossbeam_channel::never());
    deadline.until = deadline.until.min(probe.until());
    let target = probe.target();
    let selector = target.profile.to_string();
    let (profile, secret, retry) =
        driver::management_credentials(&selector, &deadline).map_err(stop)?;
    // Never run the messaging-only connection verifier: it can accept a session.
    driver::check_scope(&profile, &secret, None).map_err(stop)?;
    let host = profile.endpoint.as_ref().and_then(|url| url.host_str());
    if profile.id != target.profile || host.and_then(namespace_host).as_ref() != Some(&target.host)
    {
        return Err(Stop::SourceError);
    }
    let conn = Connection::open(profile, secret, retry, &deadline).map_err(stop)?;
    if conn.namespace_host != target.host || conn.scope.is_some() {
        return Err(Stop::SourceError);
    }
    let count = match conn.get(&target.source.entity, &deadline) {
        Ok(info) if !target.matches_entity(&info.path()) => return Err(Stop::SourceError),
        Ok(EntityInfo::Queue(queue)) => queue.runtime.dashboard_counts().dead_letter,
        Ok(EntityInfo::Subscription(sub)) => sub.runtime.dashboard_counts().dead_letter,
        Err(error) if matches!(error.kind, ErrorKind::Cancelled | ErrorKind::Timeout) => {
            return Err(stop(error));
        }
        _ => None,
    };
    probe.broker_count(count.and_then(|n| u64::try_from(n).ok()));
    deadline.check().map_err(stop)?;
    probe.peek(&conn.handle, conn.route())
}

pub(crate) fn summary(report: &Report, labels: bool) -> Value {
    let mut sources = Vec::new();
    for source in &report.sources {
        let mut groups = Vec::new();
        for (index, group) in source.groups.iter().enumerate() {
            let mut item = json!({
                "group": index, "count": group.messages.len(), "missing_reason": group.reason.is_none(),
                "oldest_enqueued": group.oldest_enqueued, "newest_enqueued": group.newest_enqueued,
            });
            if labels {
                item["reason"] = json!(group.reason);
                item["property_value"] = json!(group.property_value);
            }
            groups.push(item);
        }
        sources.push(json!({
            "target": source.target, "coverage": source.coverage, "stop": source.stop,
            "inspected": source.inspected, "body_bytes": source.body_bytes, "groups": groups,
        }));
    }
    json!({"inspected": report.inspected, "body_bytes": report.body_bytes,
        "progress_stop": report.progress_stop, "labels_included": labels, "sources": sources})
}

pub(crate) fn failure(report: &Report) -> Option<Failure> {
    if report.sources.iter().any(|f| f.stop == Stop::Cancelled) {
        return Some(Failure::cancelled());
    }
    if report.sources.iter().any(|f| f.stop == Stop::TimeLimit) {
        return Some(Failure::timeout());
    }
    report
        .sources
        .iter()
        .any(|f| !matches!(f.coverage, Coverage::Complete | Coverage::Empty))
        .then(|| Failure::new(ErrorKind::Failed, "Incomplete scan. Check source coverage."))
}

// StreamFailure::finish can exit immediately for a blocked writer. Keep that
// boundary outside this function so even a broken pipe gets its requested file.
fn finalize(
    report: &Report,
    path: Option<&std::path::Path>,
    interrupted: Option<crate::StreamFailure>,
) -> Result<Option<Failure>, crate::StreamFailure> {
    let export_failed = path.is_some_and(|path| report.export(path).is_err());
    if let Some(mut stream) = interrupted {
        if export_failed {
            stream.error.message = "Progress interrupted. Cannot create report file.";
        }
        if stream.blocked || output_stop(stream.error.kind).is_none() {
            return Err(stream);
        }
        return Ok(Some(stream.error));
    }
    if export_failed {
        let kind = failure(report).map_or(ErrorKind::Failed, |error| error.kind);
        return Ok(Some(Failure::new(kind, "Cannot create report file.")));
    }
    Ok(failure(report))
}

#[cfg(test)]
mod tests;

impl Options {
    pub fn run(&self, timeout: Duration, format: Output, streamed: &mut Option<usize>) -> Outcome {
        self.execute(timeout, format, streamed)
            .unwrap_or_else(Into::into)
    }

    fn execute(
        &self,
        timeout: Duration,
        format: Output,
        streamed: &mut Option<usize>,
    ) -> Result<Outcome, Failure> {
        let invalid = || {
            Failure::new(
                ErrorKind::InvalidInput,
                "Check source IDs, namespace hosts, entity paths, duplicates and limits.",
            )
        };
        let targets = self
            .source
            .iter()
            .map(|spec| target(spec))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(invalid)?;
        let limits = Limits {
            per_source: self.per_source,
            total: self.limit,
            source_bytes: self.source_bytes,
            total_bytes: self.max_bytes,
            source_ms: self.source_ms,
            total_ms: u64::try_from(timeout.as_millis()).map_err(|_| invalid())?,
            property: self.property.clone(),
        };
        limits.validate(&targets).map_err(|_| invalid())?;
        if self.save.requested() {
            return self.save.write(|settings, config, filter| {
                settings.dead_letters(config, &targets, limits, filter)
            });
        }
        if !self.scan {
            return Ok(vec![json!({"preview": targets, "limits": limits})].into());
        }
        let deadline = Deadline::new(timeout)?;
        if matches!(format, Output::Jsonl) {
            *streamed = Some(0);
        }
        let mut interrupted = None;
        let report = investigation::investigate(
            targets,
            limits,
            &deadline.cancelled,
            |probe| inspect(probe, &deadline),
            |update| {
                if let Some(count) = streamed {
                    let item = json!({"progress": update});
                    if let Err(error) = crate::write_sample(COMMAND, item, &deadline, count) {
                        let reason = output_stop(error.error.kind).unwrap_or(Stop::OutputError);
                        interrupted = Some(error);
                        return Err(reason);
                    }
                }
                Ok(())
            },
        )
        .map_err(|_| invalid())?;
        let error = finalize(&report, self.out.as_deref(), interrupted)
            .map_err(crate::StreamFailure::finish)?;
        let mut outcome = Outcome {
            error,
            ..Outcome::default()
        };
        let item = summary(&report, self.include_labels);
        if let Some(count) = streamed {
            // A cancelled scan still gets a bounded chance to report partial coverage.
            let mut final_write = deadline;
            final_write.until = Instant::now() + Duration::from_secs(1);
            final_write.cancelled = crossbeam_channel::never();
            crate::write_sample(COMMAND, item, &final_write, count)
                .map_err(crate::StreamFailure::finish)?;
        } else {
            outcome.items.push(item);
        }
        Ok(outcome)
    }
}
