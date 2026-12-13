use sift_core::message::SiftMessage;
use sift_mgmt::{
    RuleInfo, SubscriptionInfo,
    rule_preview::{FilterSample, MatchBudget, PreparedFilter, PreviewError},
};

use crate::EntityPath;

use super::Deliveries;

pub const TOPIC_FILTER_WORK: usize = 4_000_000;

/// Evaluate the published demo's rules: any matching rule admits the message
/// once, unsupported filters or actions are skipped, and work is bounded.
pub fn topic_deliveries<'a>(
    topic: &str,
    messages: &[SiftMessage],
    subscriptions: &[SubscriptionInfo],
    rules_for: impl Fn(&str) -> Option<&'a [RuleInfo]>,
    warning: &mut Option<String>,
    budget: &mut MatchBudget,
) -> Result<Deliveries, PreviewError> {
    let mut deliveries = Vec::new();
    for subscription in subscriptions {
        let name = &subscription.properties.name;
        let Some(rules) = rules_for(name) else {
            warning.get_or_insert_with(|| format!("Skipped {name}: simulation rules unavailable."));
            continue;
        };
        let filters: Vec<_> = rules
            .iter()
            .filter_map(|rule| {
                let rule = &rule.properties;
                let error = if rule.action.is_some() {
                    "SQL actions are unsupported in the simulation.".into()
                } else {
                    match PreparedFilter::new(&rule.filter) {
                        Ok(filter) => return Some((rule.name.as_str(), filter)),
                        Err(error) => error.to_string(),
                    }
                };
                warning.get_or_insert_with(|| format!("Skipped {name}/{}: {error}", rule.name));
                None
            })
            .collect();
        let mut matched = Vec::new();
        for message in messages {
            let sample = FilterSample::from(message);
            for (rule_name, filter) in &filters {
                match filter.matches_with_budget(&sample, budget) {
                    Ok(true) => {
                        matched.push(message);
                        break;
                    }
                    Ok(false) => {}
                    Err(PreviewError::WorkLimit) => return Err(PreviewError::WorkLimit),
                    Err(error) => {
                        warning
                            .get_or_insert_with(|| format!("Skipped {name}/{rule_name}: {error}"));
                    }
                }
            }
        }
        if !matched.is_empty() {
            deliveries.push((
                EntityPath::Subscription {
                    topic: topic.into(),
                    name: name.clone(),
                },
                matched,
            ));
        }
    }
    Ok(deliveries
        .into_iter()
        .map(|(path, rows)| (path, rows.into_iter().cloned().collect()))
        .collect())
}
