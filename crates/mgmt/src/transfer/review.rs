use std::collections::{HashMap, HashSet};
use std::time::Instant;

use serde::Serialize;

use super::{ImportPolicy, NamespaceExport, changes_default_rule};
use crate::client::{EntityRevision, ManagementClient};
use crate::error::MgmtError;
use crate::model::{QueueProperties, RuleProperties, SubscriptionProperties, TopicProperties};

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", content = "properties", rename_all = "snake_case")]
pub enum ImportDefinition {
    Queue(QueueProperties),
    Topic(TopicProperties),
    Subscription(SubscriptionProperties),
    Rule(RuleProperties),
}

impl ImportDefinition {
    fn same_address(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Queue(a), Self::Queue(b)) => a.name.eq_ignore_ascii_case(&b.name),
            (Self::Topic(a), Self::Topic(b)) => a.name.eq_ignore_ascii_case(&b.name),
            (Self::Subscription(a), Self::Subscription(b)) => {
                a.topic.eq_ignore_ascii_case(&b.topic) && a.name.eq_ignore_ascii_case(&b.name)
            }
            (Self::Rule(a), Self::Rule(b)) => {
                a.topic.eq_ignore_ascii_case(&b.topic)
                    && a.subscription.eq_ignore_ascii_case(&b.subscription)
                    && a.name.eq_ignore_ascii_case(&b.name)
            }
            _ => false,
        }
    }

    fn same_settings(&self, other: &Self) -> bool {
        if self == other {
            return true;
        }
        // Azure entity addresses are case-insensitive. Keep both spellings in
        // the review, but compare the actual settings independently of them.
        let mut other = other.clone();
        match (self, &mut other) {
            (Self::Queue(a), Self::Queue(b)) => b.name.clone_from(&a.name),
            (Self::Topic(a), Self::Topic(b)) => b.name.clone_from(&a.name),
            (Self::Subscription(a), Self::Subscription(b)) => {
                b.topic.clone_from(&a.topic);
                b.name.clone_from(&a.name);
            }
            (Self::Rule(a), Self::Rule(b)) => {
                if a.name.eq_ignore_ascii_case("$Default")
                    && !changes_default_rule(a)
                    && !changes_default_rule(b)
                {
                    return true;
                }
                b.topic.clone_from(&a.topic);
                b.subscription.clone_from(&a.subscription);
                b.name.clone_from(&a.name);
            }
            _ => return false,
        }
        *self == other
    }

    fn top_level_name(&self) -> Option<&str> {
        match self {
            Self::Queue(queue) => Some(&queue.name),
            Self::Topic(topic) => Some(&topic.name),
            _ => None,
        }
    }

    fn forwarding_targets(&self) -> [Option<&str>; 2] {
        match self {
            Self::Queue(q) => [
                q.forward_to.as_deref(),
                q.forward_dead_lettered_messages_to.as_deref(),
            ],
            Self::Subscription(s) => [
                s.forward_to.as_deref(),
                s.forward_dead_lettered_messages_to.as_deref(),
            ],
            _ => [None, None],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportBlock {
    LookupDenied,
    LookupUnverified,
    MissingRevision,
    SubscriptionDisappeared,
    RuleReplacementUnavailable,
    InitialRuleUnavailable,
    ForwardingTargetMissing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "state", content = "reason", rename_all = "snake_case")]
pub enum ImportDecision {
    Create,
    Update,
    Unchanged,
    Skip,
    BrokerDefault,
    Blocked(ImportBlock),
}

#[derive(Debug, Serialize)]
pub struct ImportRow {
    pub desired: ImportDefinition,
    pub existing: Option<ImportDefinition>,
    pub decision: ImportDecision,
    #[serde(skip)]
    revision: Option<EntityRevision>,
}

#[derive(Debug, Serialize)]
pub struct ImportReview {
    rows: Vec<ImportRow>,
    #[serde(skip)]
    destination: url::Url,
}

impl ImportReview {
    #[must_use]
    pub fn rows(&self) -> &[ImportRow] {
        &self.rows
    }

    #[must_use]
    pub fn can_apply(&self) -> bool {
        self.rows
            .iter()
            .all(|row| !matches!(row.decision, ImportDecision::Blocked(_)))
    }
}

type Observation = Result<Option<(ImportDefinition, Option<EntityRevision>)>, MgmtError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportResult {
    Created,
    Updated,
    Unchanged,
    Skipped,
    Denied,
    Conflict,
    Rejected,
    Unconfirmed,
    NotAttempted,
}

#[derive(Debug, Serialize)]
pub struct ImportRowResult {
    pub definition: ImportDefinition,
    pub result: ImportResult,
}

#[derive(Debug, Serialize)]
pub struct ImportReceipt {
    pub rows: Vec<ImportRowResult>,
}

/// Apply the decisions made against this destination. A changed revision falls
/// through the service's conditional write and never becomes a blind retry.
pub async fn apply_reviewed_import(
    client: &ManagementClient,
    review: ImportReview,
    deadline: Option<Instant>,
) -> Result<ImportReceipt, MgmtError> {
    if client.management_endpoint() != &review.destination {
        return Err(MgmtError::StaleRevision);
    }
    let mut may_write = review.can_apply();
    let mut rows = Vec::with_capacity(review.rows.len());
    for row in review.rows {
        let result = match row.decision {
            ImportDecision::Unchanged => ImportResult::Unchanged,
            ImportDecision::Skip | ImportDecision::BrokerDefault => ImportResult::Skipped,
            ImportDecision::Blocked(_) => ImportResult::NotAttempted,
            ImportDecision::Create | ImportDecision::Update if !may_write => {
                ImportResult::NotAttempted
            }
            ImportDecision::Create | ImportDecision::Update => {
                let result = apply_row(client, &row, deadline).await;
                may_write = matches!(result, ImportResult::Created | ImportResult::Updated);
                result
            }
        };
        rows.push(ImportRowResult {
            definition: row.desired,
            result,
        });
    }
    Ok(ImportReceipt { rows })
}

async fn apply_row(
    client: &ManagementClient,
    row: &ImportRow,
    deadline: Option<Instant>,
) -> ImportResult {
    let operation = apply_definition(client, &row.desired, row.revision.as_ref());
    let result = if let Some(deadline) = deadline {
        if Instant::now() >= deadline {
            return ImportResult::NotAttempted;
        }
        match tokio::time::timeout_at(deadline.into(), operation).await {
            Ok(result) => result,
            Err(_) => return ImportResult::Unconfirmed,
        }
    } else {
        operation.await
    };
    match result {
        Ok(()) if row.decision == ImportDecision::Create => ImportResult::Created,
        Ok(()) => ImportResult::Updated,
        Err(MgmtError::Forbidden { .. } | MgmtError::Unauthorized { .. }) => ImportResult::Denied,
        Err(MgmtError::Conflict { .. } | MgmtError::StaleRevision) => ImportResult::Conflict,
        Err(MgmtError::BadRequest { .. } | MgmtError::NotFound { .. }) => ImportResult::Rejected,
        Err(_) => ImportResult::Unconfirmed,
    }
}

fn block_forwarding_to_later_creates(rows: &mut [ImportRow]) {
    let mut pending: HashSet<_> = rows
        .iter()
        .filter(|row| row.decision == ImportDecision::Create)
        .filter_map(|row| row.desired.top_level_name().map(str::to_ascii_lowercase))
        .collect();
    for row in rows {
        if matches!(
            row.decision,
            ImportDecision::Create | ImportDecision::Update
        ) {
            if row
                .desired
                .forwarding_targets()
                .into_iter()
                .flatten()
                .any(|target| {
                    let uri = url::Url::parse(target);
                    let path = uri
                        .as_ref()
                        .map_or(target, |url| url.path().trim_start_matches('/'));
                    pending.contains(&path.to_ascii_lowercase())
                })
            {
                row.decision = ImportDecision::Blocked(ImportBlock::ForwardingTargetMissing);
            }
            if let Some(name) = row.desired.top_level_name() {
                pending.remove(&name.to_ascii_lowercase());
            }
        }
    }
}

async fn apply_definition(
    client: &ManagementClient,
    definition: &ImportDefinition,
    revision: Option<&EntityRevision>,
) -> Result<(), MgmtError> {
    match (definition, revision) {
        (ImportDefinition::Queue(props), None) => client.create_queue(props).await.map(drop),
        (ImportDefinition::Queue(props), Some(revision)) => {
            client.update_queue_at(props, revision).await.map(drop)
        }
        (ImportDefinition::Topic(props), None) => client.create_topic(props).await.map(drop),
        (ImportDefinition::Topic(props), Some(revision)) => {
            client.update_topic_at(props, revision).await.map(drop)
        }
        (ImportDefinition::Subscription(props), None) => {
            client.create_subscription(props).await.map(drop)
        }
        (ImportDefinition::Subscription(props), Some(revision)) => client
            .update_subscription_at(props, revision)
            .await
            .map(drop),
        (ImportDefinition::Rule(props), None) => client.create_rule(props).await.map(drop),
        (ImportDefinition::Rule(_), Some(_)) => Err(MgmtError::RuleReplacementUnavailable),
    }
}

/// Read the selected destination without attempting writes. Retain the two
/// exact typed definitions for the review and distinguish unreadable from absent.
pub async fn review_import(
    client: &ManagementClient,
    data: &NamespaceExport,
    policy: ImportPolicy,
) -> Result<ImportReview, MgmtError> {
    data.validate_version()
        .map_err(|error| MgmtError::BadRequest {
            detail: error.to_string(),
        })?;
    data.validate_contents()
        .map_err(|detail| MgmtError::BadRequest { detail })?;
    let mut rows = Vec::with_capacity(data.entity_count());
    for desired in &data.queues {
        let seen = client.observe_queue(&desired.name).await.map(|entry| {
            entry.map(|(queue, revision)| (ImportDefinition::Queue(queue.properties), revision))
        });
        rows.push(review_row(
            ImportDefinition::Queue(desired.clone()),
            seen,
            policy,
        ));
    }
    for desired in &data.topics {
        let seen = client.observe_topic(&desired.name).await.map(|entry| {
            entry.map(|(topic, revision)| (ImportDefinition::Topic(topic.properties), revision))
        });
        rows.push(review_row(
            ImportDefinition::Topic(desired.clone()),
            seen,
            policy,
        ));
    }
    for desired in &data.subscriptions {
        let seen = client
            .observe_subscription(&desired.topic, &desired.name)
            .await
            .map(|entry| {
                entry.map(|(sub, revision)| {
                    (ImportDefinition::Subscription(sub.properties), revision)
                })
            });
        rows.push(review_row(
            ImportDefinition::Subscription(desired.clone()),
            seen,
            policy,
        ));
    }
    block_forwarding_to_later_creates(&mut rows);
    review_rules(client, data, policy, &mut rows).await;
    Ok(ImportReview {
        rows,
        destination: client.management_endpoint().clone(),
    })
}

async fn review_rules(
    client: &ManagementClient,
    data: &NamespaceExport,
    policy: ImportPolicy,
    rows: &mut Vec<ImportRow>,
) {
    let defaults: HashMap<_, _> = data
        .rules
        .iter()
        .filter(|rule| rule.name.eq_ignore_ascii_case("$Default"))
        .map(|rule| {
            (
                (
                    rule.topic.to_ascii_lowercase(),
                    rule.subscription.to_ascii_lowercase(),
                ),
                rule,
            )
        })
        .collect();
    let mut new_subscriptions = HashSet::new();
    for row in rows.iter_mut() {
        if let (ImportDefinition::Subscription(sub), ImportDecision::Create) =
            (&row.desired, row.decision)
        {
            let address = (
                sub.topic.to_ascii_lowercase(),
                sub.name.to_ascii_lowercase(),
            );
            if defaults
                .get(&address)
                .is_none_or(|rule| changes_default_rule(rule))
            {
                row.decision = ImportDecision::Blocked(ImportBlock::InitialRuleUnavailable);
            }
            new_subscriptions.insert(address);
        }
    }
    let mut parents = HashMap::new();
    for desired in &data.rules {
        if changes_default_rule(desired) && rows.iter().any(|row| {
            matches!(&row.existing, Some(ImportDefinition::Subscription(sub))
                if sub.topic.eq_ignore_ascii_case(&desired.topic) && sub.name.eq_ignore_ascii_case(&desired.subscription))
        }) && let Err(error) = client.get_subscription(&desired.topic, &desired.subscription).await {
            let mut row = blocked_lookup(ImportDefinition::Rule(desired.clone()), &error);
            if matches!(error, MgmtError::NotFound { .. }) {
                row.decision = ImportDecision::Blocked(ImportBlock::SubscriptionDisappeared);
            }
            rows.push(row);
            continue;
        }
        let creating_parent = new_subscriptions.contains(&(
            desired.topic.to_ascii_lowercase(),
            desired.subscription.to_ascii_lowercase(),
        ));
        if desired.name.eq_ignore_ascii_case("$Default") && creating_parent {
            // A subscription creates its default rule itself. Do not recreate
            // the parent when the requested default is different.
            rows.push(ImportRow {
                desired: ImportDefinition::Rule(desired.clone()),
                existing: None,
                decision: if changes_default_rule(desired) {
                    ImportDecision::Blocked(ImportBlock::InitialRuleUnavailable)
                } else {
                    ImportDecision::BrokerDefault
                },
                revision: None,
            });
            continue;
        }
        let key = (&desired.topic, &desired.subscription);
        let rules = match parents.entry(key) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                let rules = match client
                    .list_rules(&desired.topic, &desired.subscription)
                    .await
                {
                    Ok(rules) => Ok(rules),
                    Err(MgmtError::NotFound { .. }) if creating_parent => Ok(Vec::new()),
                    Err(error) => Err(error),
                };
                entry.insert(rules)
            }
        };
        let row = match rules {
            Ok(rules) => {
                let seen = rules
                    .iter()
                    .find(|rule| rule.properties.name.eq_ignore_ascii_case(&desired.name))
                    .map(|rule| (ImportDefinition::Rule(rule.properties.clone()), None));
                review_row(ImportDefinition::Rule(desired.clone()), Ok(seen), policy)
            }
            Err(error) => blocked_lookup(ImportDefinition::Rule(desired.clone()), error),
        };
        rows.push(row);
    }
}

fn blocked_lookup(desired: ImportDefinition, error: &MgmtError) -> ImportRow {
    let reason = match error {
        MgmtError::Forbidden { .. } | MgmtError::Unauthorized { .. } => ImportBlock::LookupDenied,
        _ => ImportBlock::LookupUnverified,
    };
    ImportRow {
        desired,
        existing: None,
        decision: ImportDecision::Blocked(reason),
        revision: None,
    }
}

fn review_row(desired: ImportDefinition, seen: Observation, policy: ImportPolicy) -> ImportRow {
    let (existing, revision) = match seen {
        Ok(Some((existing, revision))) => (Some(existing), revision),
        Ok(None) => (None, None),
        Err(error) => return blocked_lookup(desired, &error),
    };
    let decision = match &existing {
        None => ImportDecision::Create,
        Some(existing) if !existing.same_address(&desired) => {
            ImportDecision::Blocked(ImportBlock::LookupUnverified)
        }
        Some(existing) if existing.same_settings(&desired) => ImportDecision::Unchanged,
        Some(_) if policy == ImportPolicy::Skip => ImportDecision::Skip,
        Some(_) if matches!(desired, ImportDefinition::Rule(_)) => {
            ImportDecision::Blocked(ImportBlock::RuleReplacementUnavailable)
        }
        Some(_) if revision.is_some() => ImportDecision::Update,
        Some(_) => ImportDecision::Blocked(ImportBlock::MissingRevision),
    };
    ImportRow {
        desired,
        existing,
        decision,
        revision,
    }
}
