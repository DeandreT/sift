//! User-selected, preview-first namespace reads. Never print the search key.
use std::io::Read;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use clap::Args;
use serde_json::{Value, json};
use sift_backend::MessageSource;
use sift_backend::archive::namespace_host;
use sift_backend::archive::reader::{Bounds, Stop};
use sift_backend::investigation::search::{InspectError, Mode, Query, Results};
use sift_backend::investigation::{Limits, Probe, Target};

use crate::args::Output;
use crate::driver::{self, Connection, Deadline};
use crate::investigation::{failure, output_stop, target};
use crate::output::{ErrorKind, Failure, Outcome};

#[derive(Debug, Args)]
pub struct Options {
    #[command(flatten)]
    save: crate::saved::Destination,
    /// Repeat `main:PROFILE_UUID@HOST/queue/NAME` or `dlq:PROFILE_UUID@HOST/sub/TOPIC/SUB`.
    #[arg(long, required = true)]
    source: Vec<String>,
    /// Private typed ID JSON file: type (string, ulong, uuid or binary) and value.
    #[arg(long)]
    id_file: PathBuf,
    /// Find by correlation rather than message ID. Trace always uses correlation.
    #[arg(long)]
    correlation: bool,
    /// Start the read. Without this flag, only review targets and limits.
    #[arg(long)]
    scan: bool,
    /// Recheck one matching `SOURCE_INDEX:SEQUENCE` and disclose private headers on stdout.
    #[arg(long, requires = "scan")]
    inspect: Option<String>,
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
}

pub(crate) fn read_id(
    path: &std::path::Path,
) -> Result<sift_core::message::PropertyValue, Failure> {
    let mut bytes = Vec::new();
    if !path.is_file() {
        return Err(invalid());
    }
    std::fs::File::open(path)
        .and_then(|file| file.take(32769).read_to_end(&mut bytes))
        .map_err(|_| invalid())?;
    if bytes.len() > 32768 {
        return Err(invalid());
    }
    serde_json::from_slice(&bytes).map_err(|_| invalid())
}

fn source(spec: &str) -> Option<Target> {
    let (queue, path) = spec.split_once(':')?;
    let mut selected = target(path)?;
    match queue {
        "main" => selected.source = MessageSource::main(selected.source.entity),
        "dlq" => (),
        _ => return None,
    }
    Some(selected)
}

fn invalid() -> Failure {
    Failure::new(
        ErrorKind::InvalidInput,
        "Check private typed ID file, sources, inspection coordinates and limits.",
    )
}

pub(crate) fn connect(
    probe: &Probe<'_>,
    overall: &Deadline,
    pin: Option<&sift_backend::investigation::saved::Pin>,
) -> Result<Connection, Stop> {
    let stop = |error: Failure| output_stop(error.kind).unwrap_or(Stop::SourceError);
    let mut deadline = overall.with_input(&crossbeam_channel::never());
    deadline.until = deadline.until.min(probe.until());
    let selected = probe.target();
    // The messaging-only verifier can accept a session. Never invoke it here.
    let (profile, secret, retry) =
        driver::management_credentials(&selected.profile.to_string(), &deadline).map_err(stop)?;
    if let Some(pin) = pin {
        pin.check_profile(&profile).map_err(|_| Stop::SourceError)?;
    }
    driver::check_scope(&profile, &secret, None).map_err(stop)?;
    let host = profile.endpoint.as_ref().and_then(|url| url.host_str());
    if profile.id != selected.profile
        || host.and_then(namespace_host).as_ref() != Some(&selected.host)
    {
        return Err(Stop::SourceError);
    }
    let conn = Connection::open(profile, secret, retry, &deadline).map_err(stop)?;
    if conn.namespace_host != selected.host || conn.scope.is_some() {
        return Err(Stop::SourceError);
    }
    Ok(conn)
}

fn inspect(
    results: &Results,
    selected: (usize, i64),
    conn: Option<&Connection>,
    deadline: &Deadline,
) -> Result<Value, InspectError> {
    let limits = &results.report.limits;
    let index = results
        .hits
        .iter()
        .position(|h| h.source == selected.0 && h.sequence == selected.1.to_string())
        .ok_or(InspectError::Gone)?;
    let conn = conn.ok_or(InspectError::Read(Stop::SourceError))?;
    let bounds = Bounds {
        bytes: limits.source_bytes.min(limits.total_bytes),
        count: 1,
        until: deadline
            .until
            .min(Instant::now() + Duration::from_millis(limits.source_ms)),
        cancel: deadline.cancelled.clone(),
    };
    let detail = results.inspect(index, &conn.handle, conn.route(), &bounds)?;
    Ok(json!({"source": selected.0, "detail": detail}))
}

impl Options {
    fn query(&self, trace: bool, timeout: Duration) -> Result<Query, Failure> {
        let mode = if trace {
            Mode::Trace
        } else if self.correlation {
            Mode::Correlation
        } else {
            Mode::Message
        };
        let query = Query {
            version: 1,
            mode,
            targets: self
                .source
                .iter()
                .map(|s| source(s))
                .collect::<Option<_>>()
                .ok_or_else(invalid)?,
            id: read_id(&self.id_file)?,
            limits: Limits {
                per_source: self.per_source,
                total: self.limit,
                source_bytes: self.source_bytes,
                total_bytes: self.max_bytes,
                source_ms: self.source_ms,
                total_ms: u64::try_from(timeout.as_millis()).map_err(|_| invalid())?,
                property: None,
            },
        };
        query.validate().map_err(|_| invalid())?;
        Ok(query)
    }

    pub fn run(
        &self,
        trace: bool,
        timeout: Duration,
        format: Output,
        streamed: &mut Option<usize>,
    ) -> Outcome {
        self.execute(trace, timeout, format, streamed)
            .unwrap_or_else(Into::into)
    }

    fn selection(&self, count: usize) -> Result<Option<(usize, i64)>, Failure> {
        let Some(text) = &self.inspect else {
            return Ok(None);
        };
        let (index, sequence) = text.split_once(':').ok_or_else(invalid)?;
        let index = index.parse::<usize>().map_err(|_| invalid())?;
        let sequence = sequence.parse::<i64>().map_err(|_| invalid())?;
        if index >= count || sequence < 0 {
            return Err(invalid());
        }
        Ok(Some((index, sequence)))
    }

    fn execute(
        &self,
        trace: bool,
        timeout: Duration,
        format: Output,
        streamed: &mut Option<usize>,
    ) -> Result<Outcome, Failure> {
        let command = if trace {
            "namespace.trace"
        } else {
            "namespace.find"
        };
        let query = self.query(trace, timeout)?;
        if self.save.requested() {
            return self
                .save
                .write(|settings, config, filter| settings.search(config, &query, filter));
        }
        if !self.scan {
            return Ok(vec![
                json!({"preview":query.targets, "mode":query.mode, "limits":query.limits}),
            ]
            .into());
        }
        let selection = self.selection(query.targets.len())?;
        let mut deadline = Deadline::new(timeout)?;
        if matches!(format, Output::Jsonl) {
            *streamed = Some(0);
        }
        let mut pinned = None;
        let mut interrupted = None;
        let results = query
            .run(
                &deadline.cancelled,
                |probe| {
                    let conn = connect(probe, &deadline, None)?;
                    let result = probe.peek(&conn.handle, conn.route());
                    if selection.is_some_and(|(index, _)| index == probe.index()) {
                        pinned = Some(conn);
                    }
                    result
                },
                |update| {
                    if let Some(count) = streamed
                        && let Err(error) = crate::write_sample(
                            command,
                            json!({"progress":update}),
                            &deadline,
                            count,
                        )
                    {
                        let stop = output_stop(error.error.kind).unwrap_or(Stop::OutputError);
                        interrupted = Some(error);
                        return Err(stop);
                    }
                    Ok(())
                },
            )
            .map_err(|_| invalid())?;
        let mut error = failure(&results.report);
        let mut item = json!(results);
        if let Some(stream) = interrupted {
            if stream.blocked || output_stop(stream.error.kind).is_none() {
                return Err(stream.finish());
            }
            error = Some(stream.error);
        } else if let Some(selected) = selection
            && !results
                .report
                .sources
                .iter()
                .any(|s| s.stop == Stop::Cancelled)
        {
            match inspect(&results, selected, pinned.as_ref(), &deadline) {
                Ok(detail) => item["inspection"] = detail,
                Err(reason) => {
                    let label = if reason == InspectError::Gone
                        && !results.hits.iter().any(|hit| {
                            hit.source == selected.0 && hit.sequence == selected.1.to_string()
                        }) {
                        "No matching hit in inspected rows."
                    } else {
                        reason.label()
                    };
                    item["inspection_error"] = json!(label);
                    error.get_or_insert_with(|| match reason {
                        InspectError::Read(Stop::Cancelled) => Failure::cancelled(),
                        InspectError::Read(Stop::TimeLimit) => Failure::timeout(),
                        _ => Failure::new(ErrorKind::Failed, label),
                    });
                }
            }
        }
        let mut outcome = Outcome {
            error,
            ..Outcome::default()
        };
        if let Some(count) = streamed {
            deadline.until = Instant::now() + Duration::from_secs(1);
            deadline.cancelled = crossbeam_channel::never();
            crate::write_sample(command, item, &deadline, count)
                .map_err(crate::StreamFailure::finish)?;
        } else {
            outcome.items.push(item);
        }
        Ok(outcome)
    }
}
