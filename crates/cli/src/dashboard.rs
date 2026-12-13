//! Namespace count snapshots over the same typed reads as `entity list/get`.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::time::{Duration, Instant};

use clap::{Args, ValueEnum};
use serde_json::{Value, json};
use sift_backend::{EntityInfo, EntityPath};
use sift_core::config::{NamespaceProfile, ProfileEnvironment};
use sift_mgmt::model::DashboardCounts;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use crate::args::Listing;
use crate::driver::{self, Connection, Deadline};
use crate::output::{ErrorKind, Failure};
use crate::records;

#[derive(Debug, Args)]
pub struct Options {
    /// Match an entity path or the selected profile name, case-insensitively.
    #[arg(long)]
    filter: Option<String>,
    #[arg(long, value_enum)]
    environment: Option<Environment>,
    /// Show only entities with messages in their regular dead-letter queue.
    #[arg(long)]
    dlq_only: bool,
    #[arg(long, value_enum, default_value = "kind")]
    sort: Sort,
    #[arg(long)]
    descending: bool,
    /// Number of samples to emit (requires --output jsonl).
    #[arg(long, value_parser = clap::value_parser!(u8).range(2..=24))]
    pub watch: Option<u8>,
    /// Delay between completed samples, subject to the overall request deadline.
    #[arg(long, requires = "watch", value_parser = clap::value_parser!(u64).range(1_000..=60_000))]
    interval_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Environment {
    Prod,
    Staging,
    Dev,
    Untagged,
}

impl Environment {
    fn matches(self, environment: Option<ProfileEnvironment>) -> bool {
        match self {
            Self::Prod => environment == Some(ProfileEnvironment::Prod),
            Self::Staging => environment == Some(ProfileEnvironment::Staging),
            Self::Dev => environment == Some(ProfileEnvironment::Dev),
            Self::Untagged => environment.is_none(),
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Sort {
    Kind,
    Name,
    Active,
    DeadLetter,
    Scheduled,
    Total,
    SizeQuota,
}

#[derive(Debug)]
struct Row {
    entity: EntityInfo,
    path: EntityPath,
    name: String,
    counts: DashboardCounts,
    size: Option<u64>,
    quota: Option<u64>,
}

impl Row {
    fn from_entity(entity: EntityInfo) -> Option<Self> {
        let (counts, size, quota) = match &entity {
            EntityInfo::Queue(queue) => (
                queue.runtime.dashboard_counts(),
                queue.runtime.observed_size(),
                queue.observed_quota(),
            ),
            EntityInfo::Subscription(sub) => (
                sub.runtime.dashboard_counts(),
                sub.runtime.observed_size(),
                None,
            ),
            EntityInfo::Topic(_) | EntityInfo::Rule(_) => return None,
        };
        let path = entity.path();
        Some(Self {
            name: path.to_string().to_lowercase(),
            entity,
            path,
            counts,
            size,
            quota,
        })
    }

    fn kind(&self) -> &'static str {
        match &self.path {
            EntityPath::Queue(_) => "queue",
            _ => "subscription",
        }
    }

    fn size_order(&self, other: &Self, descending: bool) -> Ordering {
        match (self.size, other.size) {
            (Some(a), Some(b)) => {
                let order = match (self.quota, other.quota) {
                    (Some(a_quota), Some(b_quota)) => (u128::from(a) * u128::from(b_quota))
                        .cmp(&(u128::from(b) * u128::from(a_quota))),
                    _ => self.quota.is_some().cmp(&other.quota.is_some()),
                }
                .then_with(|| a.cmp(&b));
                by_direction(order, descending)
            }
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => Ordering::Equal,
        }
    }
}

fn by_direction(order: Ordering, descending: bool) -> Ordering {
    if descending { order.reverse() } else { order }
}

fn filter_and_sort(rows: &mut Vec<Row>, options: &Options, profile: &NamespaceProfile) {
    let query = options
        .filter
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_lowercase();
    let profile_matches = profile.name.to_lowercase().contains(&query);
    rows.retain(|row| {
        options
            .environment
            .is_none_or(|env| env.matches(profile.environment))
            && (!options.dlq_only || row.counts.dead_letter > Some(0))
            && (profile_matches || row.name.contains(&query))
    });
    rows.sort_by(|a, b| {
        let count = |left: Option<i128>, right: Option<i128>| match (left, right) {
            (Some(x), Some(y)) => by_direction(x.cmp(&y), options.descending),
            _ => right.is_some().cmp(&left.is_some()),
        };
        let order = match options.sort {
            Sort::Kind => by_direction(a.kind().cmp(b.kind()), options.descending),
            Sort::Name => by_direction(a.name.cmp(&b.name), options.descending),
            Sort::Active => count(a.counts.active, b.counts.active),
            Sort::DeadLetter => count(a.counts.dead_letter, b.counts.dead_letter),
            Sort::Scheduled => count(a.counts.scheduled, b.counts.scheduled),
            Sort::Total => count(a.counts.total(), b.counts.total()),
            Sort::SizeQuota => a.size_order(b, options.descending),
        };
        order
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.kind().cmp(b.kind()))
            .then_with(|| a.path.to_string().cmp(&b.path.to_string()))
    });
}

#[derive(Debug)]
struct Snapshot {
    rows: Vec<Row>,
    issues: Vec<Value>,
}

fn read_snapshot(
    conn: &Connection,
    deadline: &Deadline,
    target: Option<&EntityPath>,
) -> Result<Snapshot, Failure> {
    if let Some(target) = target {
        return Ok(Snapshot {
            rows: Row::from_entity(conn.get(target, deadline)?)
                .into_iter()
                .collect(),
            issues: Vec::new(),
        });
    }

    let queues = conn.list(&Listing::Queues, deadline);
    if let Err(error) = &queues
        && terminal(error)
    {
        return Err(error.clone());
    }
    let topics = conn.list(&Listing::Topics, deadline);
    if let Err(error) = &topics
        && terminal(error)
    {
        return Err(error.clone());
    }
    if let (Err(error), Err(_)) = (queues.as_ref(), &topics) {
        return Err(error.clone());
    }

    let mut snapshot = Snapshot {
        rows: Vec::new(),
        issues: Vec::new(),
    };
    match queues {
        Ok(queues) => snapshot
            .rows
            .extend(queues.into_iter().filter_map(Row::from_entity)),
        Err(error) => snapshot
            .issues
            .push(json!({ "collection": "queues", "error": error })),
    }
    match topics {
        Ok(topics) => {
            for topic in topics {
                let EntityInfo::Topic(topic) = topic else {
                    continue;
                };
                let name = topic.properties.name;
                match conn.list(&Listing::Subscriptions(name.clone()), deadline) {
                    Ok(subs) => snapshot
                        .rows
                        .extend(subs.into_iter().filter_map(Row::from_entity)),
                    Err(error) if terminal(&error) => return Err(error),
                    Err(error) => snapshot.issues.push(json!({
                        "collection": "subscriptions", "topic": name, "error": error,
                    })),
                }
            }
        }
        Err(error) => snapshot
            .issues
            .push(json!({ "collection": "topics", "error": error })),
    }
    Ok(snapshot)
}

fn terminal(error: &Failure) -> bool {
    matches!(error.kind, ErrorKind::Timeout | ErrorKind::Cancelled)
}

#[derive(Debug, Default)]
struct History {
    rows: HashMap<EntityPath, Vec<DashboardCounts>>,
    last_complete: Option<(OffsetDateTime, Instant)>,
}

fn trend(samples: &[DashboardCounts], count: impl Fn(&DashboardCounts) -> Option<i128>) -> Value {
    let observed: Vec<_> = samples.iter().filter_map(&count).collect();
    let latest = samples.last().and_then(count);
    let previous = observed.iter().rev().nth(1);
    json!({
        "samples": observed.len(),
        "last_delta": latest.zip(previous).map(|(last, before)| (last - before).to_string()),
        "window_delta": previous.and(latest).zip(observed.first())
            .map(|(last, first)| (last - first).to_string()),
        "min": observed.iter().min().map(ToString::to_string),
        "max": observed.iter().max().map(ToString::to_string),
    })
}

fn snapshot_record(
    snapshot: Snapshot,
    profile: &NamespaceProfile,
    target: Option<&EntityPath>,
    options: &Options,
    history: &mut History,
) -> Value {
    let Snapshot { mut rows, issues } = snapshot;
    let loaded_count = rows.len();
    let incomplete_rows = rows
        .iter()
        .filter(|r| r.counts.total().is_none() || r.size.is_none())
        .count();
    if options.watch.is_some() {
        for row in &rows {
            history
                .rows
                .entry(row.path.clone())
                .or_default()
                .push(row.counts);
        }
    }
    filter_and_sort(&mut rows, options, profile);
    let timestamp = OffsetDateTime::now_utc();
    let sampled_at = timestamp.format(&Rfc3339).ok();
    let complete = issues.is_empty() && incomplete_rows == 0;
    if complete {
        history.last_complete = Some((timestamp, Instant::now()));
    }
    let totals = DashboardCounts::sum(rows.iter().map(|row| row.counts));
    let shown = |value: Option<i128>| {
        value
            .filter(|_| complete || !rows.is_empty())
            .map(|n| n.to_string())
    };
    let shown_totals = json!({
        "active": shown(totals.active), "dead_letter": shown(totals.dead_letter),
        "scheduled": shown(totals.scheduled), "total": shown(totals.total()),
    });
    let rows: Vec<Value> = rows
        .into_iter()
        .map(|row| {
            let mut record = records::entity(&row.entity);
            if matches!(row.entity, EntityInfo::Queue(_)) && row.quota.is_none() {
                record["max_size_bytes"] = Value::Null;
                record["description"]["max_size_in_megabytes"] = Value::Null;
            }
            record["dashboard"] = json!({
                "total": row.counts.total().map(|n| n.to_string()),
                "size_bytes": row.size.map(|bytes| bytes.to_string()),
                "quota_bytes": row.quota.map(|bytes| bytes.to_string()),
            });
            if let Some(samples) = history.rows.get(&row.path) {
                record["trend"] = json!({
                    "active": trend(samples, |sample| sample.active),
                    "dead_letter": trend(samples, |sample| sample.dead_letter),
                });
            }
            record
        })
        .collect();
    json!({
        "profile": { "id": profile.id, "name": profile.name, "environment": profile.environment },
        "scope": if target.is_some() {"entity"} else {"namespace"},
        "target": target.map(ToString::to_string),
        "sampled_at": sampled_at,
        "complete": complete,
        "last_complete_sample_at": history.last_complete.and_then(|(at, _)| at.format(&Rfc3339).ok()),
        "last_complete_sample_age_ms": history.last_complete.map(|(_, at)| u64::try_from(at.elapsed().as_millis()).unwrap_or(u64::MAX)),
        "incomplete_collections": issues,
        "incomplete_row_count": incomplete_rows,
        "loaded_count": loaded_count,
        "shown_count": rows.len(),
        "shown_totals": shown_totals,
        "rows": rows,
    })
}

pub fn run(
    profile: &str,
    target: Option<&EntityPath>,
    options: &Options,
    timeout: Duration,
    mut emit: impl FnMut(Value, &Deadline) -> Result<(), Failure>,
) -> Result<(), Failure> {
    let deadline = Deadline::new(timeout)?;
    let (profile, secret, retry) = driver::management_credentials(profile, &deadline)?;
    let conn = Connection::open(profile.clone(), secret, retry, &deadline)?;
    let interval = Duration::from_millis(options.interval_ms.unwrap_or(5_000));
    let mut history = History::default();
    let result = (|| {
        for index in 0..options.watch.unwrap_or(1) {
            if index > 0 {
                deadline.wait(&crossbeam_channel::after(interval))?;
            }
            let snapshot = read_snapshot(&conn, &deadline, target)?;
            deadline.check()?;
            emit(
                snapshot_record(snapshot, &profile, target, options, &mut history),
                &deadline,
            )?;
        }
        Ok(())
    })();
    driver::finish_read(conn, &deadline, result)
}
