//! Explicit local save and offline review. Only --scan reaches a connection.
use std::path::PathBuf;
use std::time::{Duration, Instant};

use clap::Args;
use serde_json::json;
use sift_backend::archive::reader::Stop;
use sift_backend::investigation::saved::{Criteria, Definition, Settings};
use sift_backend::investigation::search::Query;
use sift_backend::investigation::{self, Probe, Update};
use sift_core::config::AppConfig;

use crate::args::Output;
use crate::driver::Deadline;
use crate::investigation::{failure, output_stop, summary};
use crate::output::{ErrorKind, Failure, Outcome};
use crate::search::{connect, read_id};

const COMMAND: &str = "namespace.reopen";

#[derive(Debug, Args)]
pub struct Destination {
    /// Save private topology and settings to a new local file instead of scanning.
    #[arg(long, requires = "name", conflicts_with = "scan")]
    save_as: Option<PathBuf>,
    /// Non-sensitive investigation name.
    #[arg(long, requires = "save_as")]
    name: Option<String>,
    /// Store potentially sensitive IDs, source filter and grouping key in plaintext.
    #[arg(long, requires = "save_as")]
    include_values: bool,
    /// Restore this desktop source picker filter, not a broker predicate.
    #[arg(long, requires = "include_values")]
    source_filter: Option<String>,
    /// Start with just the selected sources visible on desktop.
    #[arg(long, requires = "save_as")]
    selected_only: bool,
}

fn invalid(message: &'static str) -> Failure {
    Failure::new(ErrorKind::InvalidInput, message)
}

fn config() -> Result<AppConfig, Failure> {
    AppConfig::load().map_err(|_| invalid("Cannot read saved profiles."))
}

impl Destination {
    pub fn requested(&self) -> bool {
        self.save_as.is_some()
    }

    pub fn write(
        &self,
        build: impl FnOnce(&Settings, &AppConfig, &str) -> Result<Definition, &'static str>,
    ) -> Result<Outcome, Failure> {
        let path = self
            .save_as
            .as_ref()
            .ok_or_else(|| invalid("Missing destination."))?;
        let settings = Settings {
            name: self.name.clone().unwrap_or_default(),
            selected_only: self.selected_only,
            include_values: self.include_values,
        };
        let plan = build(
            &settings,
            &config()?,
            self.source_filter.as_deref().unwrap_or_default(),
        )
        .map_err(invalid)?;
        plan.save(path)
            .map_err(|message| Failure::new(ErrorKind::Failed, message))?;
        Ok(vec![json!({"saved": true, "sources": plan.sources.len(), "values_included": self.include_values, "needs_input": plan.criteria.needs_input()})].into())
    }
}

#[derive(Debug, Args)]
pub struct Open {
    /// Local investigation definition, not a results export.
    #[arg(long)]
    file: PathBuf,
    /// Fill an omitted typed search or trace ID from private JSON.
    #[arg(long)]
    id_file: Option<PathBuf>,
    /// Fill an omitted dead-letter grouping key.
    #[arg(long)]
    property: Option<String>,
    /// Disclose potentially sensitive criteria in the local preview.
    #[arg(long, conflicts_with = "scan")]
    show_values: bool,
    /// After review, revalidate saved profiles and begin a new bounded Peek.
    #[arg(long)]
    scan: bool,
}

impl Open {
    fn load(&self) -> Result<Definition, Failure> {
        let mut plan = Definition::load(&self.file).map_err(invalid)?;
        match (&mut plan.criteria, &self.id_file, &self.property) {
            (_, None, None) => (),
            (Criteria::Search { id, .. }, Some(path), None) if id.is_none() => {
                *id = Some(read_id(path)?);
            }
            (Criteria::DeadLetters { needs_property }, None, Some(key)) if *needs_property => {
                plan.limits.property = Some(key.clone());
                *needs_property = false;
            }
            _ => return Err(invalid("Only fill a missing ID or grouping key.")),
        }
        plan.validate().map_err(invalid)?;
        Ok(plan)
    }

    pub fn run(
        &self,
        timeout: Duration,
        format: Output,
        streamed: &mut Option<usize>,
    ) -> Result<Outcome, Failure> {
        let plan = self.load()?;
        let config = config()?;
        let mut blocked = false;
        let mut sources = Vec::new();
        for pin in &plan.sources {
            let problem = pin.check(&config).err().or_else(|| {
                pin.scoped
                    .then_some("Messaging-only profile: review on desktop")
            });
            blocked |= problem.is_some();
            sources.push(json!({"target":pin.target, "name":pin.profile_name, "environment":pin.environment, "problem":problem}));
        }
        if !self.scan || blocked || plan.criteria.needs_input() {
            let mut limits = plan.limits.clone();
            let property = limits.property.take();
            let mut item = json!({"name":plan.name, "mode":plan.criteria.label(), "sources":sources, "limits":limits, "selected_only":plan.selected_only, "filtered":!plan.source_filter.is_empty(), "grouped":property.is_some(), "needs_input":plan.criteria.needs_input(), "offline":true, "entities_verified":false});
            if let Criteria::Search { id_type, .. } = &plan.criteria {
                item["id_type"] = json!(id_type);
            }
            if self.show_values {
                item["criteria"] = json!(plan.criteria);
                item["source_filter"] = json!(plan.source_filter);
                item["property"] = json!(property);
            }
            let error = if blocked {
                Some(Failure::new(
                    ErrorKind::Conflict,
                    "Unresolved sources. Check each profile before scanning.",
                ))
            } else if self.scan {
                Some(invalid("Supply the missing ID or grouping key."))
            } else {
                None
            };
            return Ok(Outcome {
                items: vec![item],
                error,
            });
        }
        scan(&plan, timeout, format, streamed)
    }
}

fn scan(
    plan: &Definition,
    timeout: Duration,
    format: Output,
    streamed: &mut Option<usize>,
) -> Result<Outcome, Failure> {
    let mut limits = plan.limits.clone();
    let effective = timeout.min(Duration::from_millis(limits.total_ms));
    limits.total_ms =
        u64::try_from(effective.as_millis()).map_err(|_| invalid("Invalid deadline."))?;
    let mut deadline = Deadline::new(effective)?;
    if matches!(format, Output::Jsonl) {
        *streamed = Some(0);
    }
    let mut interrupted = None;
    let emit = |update: Update| {
        if let Some(count) = streamed
            && let Err(error) =
                crate::write_sample(COMMAND, json!({"progress":update}), &deadline, count)
        {
            let stop = output_stop(error.error.kind).unwrap_or(Stop::OutputError);
            interrupted = Some(error);
            return Err(stop);
        }
        Ok(())
    };
    let inspect = |probe: &mut Probe<'_>| {
        let pin = &plan.sources[probe.index()];
        let conn = connect(probe, &deadline, Some(pin))?;
        probe.peek(&conn.handle, conn.route())
    };
    let targets = plan.targets();
    let (item, mut error) = match &plan.criteria {
        Criteria::Search {
            mode, id: Some(id), ..
        } => {
            let query = Query {
                version: 1,
                targets,
                limits,
                mode: *mode,
                id: id.clone(),
            };
            let results = query
                .run(&deadline.cancelled, inspect, emit)
                .map_err(|_| invalid("Invalid saved search."))?;
            (json!(results), failure(&results.report))
        }
        Criteria::DeadLetters {
            needs_property: false,
        } => {
            let report =
                investigation::investigate(targets, limits, &deadline.cancelled, inspect, emit)
                    .map_err(|_| invalid("Invalid dead-letter investigation."))?;
            (summary(&report, false), failure(&report))
        }
        _ => return Err(invalid("Incomplete criteria.")),
    };
    if let Some(stream) = interrupted {
        if stream.blocked || output_stop(stream.error.kind).is_none() {
            return Err(stream.finish());
        }
        error = Some(stream.error);
    }
    let mut outcome = Outcome {
        error,
        ..Outcome::default()
    };
    if let Some(count) = streamed {
        deadline.until = Instant::now() + Duration::from_secs(1);
        deadline.cancelled = crossbeam_channel::never();
        crate::write_sample(COMMAND, item, &deadline, count)
            .map_err(crate::StreamFailure::finish)?;
    } else {
        outcome.items.push(item);
    }
    Ok(outcome)
}
