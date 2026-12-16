//! Read-only multi-page archive. Keep message contents and local paths out of stdout.

use std::path::PathBuf;
use std::time::Duration;

use clap::{Args, ValueEnum};
use serde_json::json;
use sift_backend::archive::reader::{self, Bounds, Stop};
use sift_backend::archive::{self, Format, Scope, Source};
use sift_backend::{EntityPath, MessageSource, MessageSubQueue};

use crate::args::Output;
use crate::driver::{self, Deadline};
use crate::output::{ErrorKind, Failure, Outcome};

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Layout {
    Pairs,
    Jsonl,
}

#[derive(Debug, Args)]
pub struct Options {
    /// New directory, or an existing archive directory with --resume.
    #[arg(long)]
    out: PathBuf,
    #[arg(long)]
    resume: bool,
    #[arg(long, value_enum, default_value = "pairs")]
    format: Layout,
    /// Maximum additional messages. Time is bounded by --timeout-ms.
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..=100_000))]
    limit: u32,
    /// Maximum additional original body bytes (not encoded output size).
    #[arg(long, default_value_t = 67_108_864, value_parser = clap::value_parser!(u64).range(1..=reader::MAX_BYTES))]
    max_bytes: u64,
    /// Inclusive starting sequence. Repeat the original value when resuming.
    #[arg(long, default_value_t = 0, value_parser = clap::value_parser!(i64).range(0..))]
    from_sequence: i64,
}

impl Options {
    pub fn action(
        self,
        profile: String,
        entity: EntityPath,
        sub_queue: MessageSubQueue,
    ) -> Result<crate::args::Action, Failure> {
        if profile.trim().is_empty() {
            return Err(Failure::invalid_profile());
        }
        if !matches!(
            entity,
            EntityPath::Queue(_) | EntityPath::Subscription { .. }
        ) {
            return Err(Failure::invalid_target());
        }
        Ok(crate::args::Action::Archive(Request {
            profile,
            source: MessageSource { entity, sub_queue },
            options: self,
        }))
    }
}

#[derive(Debug)]
pub struct Request {
    pub profile: String,
    pub source: MessageSource,
    pub options: Options,
}

pub fn run(
    request: &Request,
    timeout: Duration,
    format: Output,
    streamed: &mut Option<usize>,
) -> Result<Outcome, Failure> {
    let deadline = Deadline::new(timeout)?;
    let (profile, secret, retry) = driver::credentials(&request.profile, &deadline)?;
    driver::check_scope(&profile, &secret, Some(&request.source.entity))?;
    // A messaging-only connection can automatically accept a session during
    // verification. Do not open it for this strictly read-only operation.
    if driver::check_scope(&profile, &secret, None).is_err() {
        return Err(Failure::new(
            ErrorKind::Unsupported,
            "Use a namespace profile or archive from the connected desktop view.",
        ));
    }
    let connection = driver::Connection::open(profile, secret, retry, &deadline)?;
    let options = &request.options;
    let source = Source {
        profile: connection.namespace,
        namespace_host: archive::namespace_host(&connection.namespace_host)
            .ok_or_else(|| failure(Stop::SourceError))?,
        source: request.source.clone(),
        scope: Scope::Peek,
        format: match options.format {
            Layout::Pairs => Format::Pairs,
            Layout::Jsonl => Format::Jsonl,
        },
        start: options.from_sequence,
    };
    let bounds = Bounds {
        count: options.limit,
        bytes: options.max_bytes,
        until: deadline.until,
        cancel: deadline.cancelled.clone(),
    };
    if matches!(format, Output::Jsonl) {
        *streamed = Some(0);
    }
    let mut pipe_error = None;
    let report = archive::capture(
        &options.out,
        source.clone(),
        options.resume,
        &bounds,
        reader::peeker(&connection.handle, connection.route(), &source, &bounds),
        |progress| {
            if let Some(count) = streamed {
                let item = json!({"archive_progress": progress});
                if let Err(error) = crate::write_sample("message.archive", item, &deadline, count) {
                    let stop = stream_stop(error.error.kind);
                    pipe_error = Some(error);
                    return Err(stop);
                }
            }
            Ok(())
        },
    );
    drop(connection);
    if let Some(error) = pipe_error {
        return Err(error.finish());
    }
    let report = report.map_err(failure)?;
    let mut outcome = Outcome::default();
    let item = json!({"archive": report});
    if let Some(count) = streamed {
        crate::write_sample("message.archive", item, &deadline, count)
            .map_err(crate::StreamFailure::finish)?;
    } else {
        outcome.items.push(item);
    }
    if !matches!(
        report.stop,
        Stop::EmptyPage | Stop::SequenceEnd | Stop::ByteLimit | Stop::CountLimit
    ) {
        outcome.error = Some(failure(report.stop));
    }
    Ok(outcome)
}

#[test]
fn archive_arguments_bind_one_bounded_read_only_source() {
    use crate::args::{Action, Cli};
    use clap::Parser as _;

    let args = [
        "sift-cli",
        "message",
        "archive",
        "--profile",
        "sample",
        "--queue",
        "events",
        "--source",
        "dead-letter",
        "--out",
        "capture",
        "--format",
        "jsonl",
        "--resume",
        "--from-sequence",
        "123",
        "--limit",
        "750",
    ];
    let cli = Cli::try_parse_from(args).expect("archive options");
    let Action::Archive(request) = cli.action().expect("read") else {
        panic!("expected archive");
    };
    assert!(request.source.is_dead_letter());
    assert!(request.options.resume);
    assert_eq!(request.options.from_sequence, 123);
    assert_eq!(request.options.limit, 750);
    assert!(Cli::try_parse_from(args.into_iter().chain(["--apply"])).is_err());
    assert!(Cli::try_parse_from(args.into_iter().chain(["--max-bytes", "0"])).is_err());
}

fn stream_stop(kind: ErrorKind) -> Stop {
    match kind {
        ErrorKind::Cancelled => Stop::Cancelled,
        ErrorKind::Timeout => Stop::TimeLimit,
        _ => Stop::OutputError,
    }
}

#[test]
fn jsonl_interruption_matches_manifest_and_terminal_exit_even_on_initial_progress() {
    use std::time::Instant;

    for (error, expected) in [
        (Failure::cancelled(), "cancelled"),
        (Failure::timeout(), "time_limit"),
    ] {
        for after in [0, 1] {
            let temp = tempfile::tempdir().expect("folder");
            let root = temp.path().join("archive");
            let report = archive::capture(
                &root,
                Source {
                    profile: uuid::Uuid::nil(),
                    namespace_host: "sample.servicebus.windows.net".into(),
                    source: MessageSource::main(EntityPath::Queue("events".into())),
                    scope: Scope::Peek,
                    format: Format::Jsonl,
                    start: 1,
                },
                false,
                &Bounds {
                    count: 10,
                    bytes: 1024,
                    until: Instant::now() + Duration::from_secs(10),
                    cancel: crossbeam_channel::never(),
                },
                |_| {
                    let row = sift_backend::demo::sample_message(1, "events", false);
                    Ok(vec![archive::loaded(row)?])
                },
                |progress| {
                    if progress.messages == after {
                        return Err(stream_stop(error.kind));
                    }
                    Ok(())
                },
            )
            .expect("terminal report");
            let manifest = root
                .read_dir()
                .expect("archive")
                .flatten()
                .find(|entry| entry.file_name().to_string_lossy().starts_with("manifest-"))
                .expect("manifest");
            let json = std::fs::read(manifest.path()).expect("read");
            let saved: serde_json::Value = serde_json::from_slice(&json).expect("manifest JSON");
            assert_eq!(saved["result"]["stop"], expected);
            assert_eq!(saved["result"]["progress"]["messages"], after);
            assert_eq!(failure(report.stop).kind.exit(), error.kind.exit());
        }
    }
}

fn failure(stop: Stop) -> Failure {
    match stop {
        Stop::Cancelled => Failure::cancelled(),
        Stop::TimeLimit => Failure::timeout(),
        Stop::InvalidLimits => Failure::new(ErrorKind::InvalidInput, stop.label()),
        Stop::InvalidCheckpoint => Failure::new(ErrorKind::Conflict, stop.label()),
        _ => Failure::new(ErrorKind::Failed, stop.label()),
    }
}
