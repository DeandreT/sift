//! Deterministic topology and traffic for the offline Sift demos.
//!
//! This data has no connection, credentials, timers, or user configuration.

mod routing;
mod workflows;

use std::collections::HashMap;
use std::hash::BuildHasher;
use std::time::Duration;

use sift_core::body::decode;
use sift_core::message::{MessageState, PropertyValue, SiftMessage};
use sift_mgmt::{
    CorrelationPropertyType, EntityRuntimeInfo, MessageCountDetails, QueueInfo, QueueProperties,
    RuleFilter, RuleInfo, RuleProperties, SubscriptionInfo, SubscriptionProperties, TopicInfo,
    TopicProperties,
};
use time::macros::datetime;

use crate::{EntityPath, MessageSource, MessageSubQueue, SessionState};

pub use routing::{TOPIC_FILTER_WORK, topic_deliveries};
pub use workflows::{
    Deliveries, Messages, SessionStates, act_on_locks, browse_session, clear_lock, has_live_lock,
    lock_message, prepare_replay, receive, receive_deferred, receive_session, renew_session,
    replay_delivery, session_state, settle_session,
};

mod fixtures;

pub use fixtures::PAYLOAD_LAB;

pub const FIRST_EVENT_SEQUENCE: i64 = 1_000;
const SEEDED_SESSION: &str = "order-1042";

#[must_use]
pub fn seed_session_states() -> SessionStates {
    SessionStates::from([(
        (
            MessageSource::main(queue_path("session-work")),
            SEEDED_SESSION.into(),
        ),
        SessionState::Present(br#"{"status":"processing","attempt":2}"#.as_slice().into()),
    )])
}

#[derive(Debug)]
pub struct Seed {
    pub queues: Vec<QueueInfo>,
    pub topics: Vec<TopicInfo>,
    pub subscriptions: HashMap<String, Vec<SubscriptionInfo>>,
    pub rules: HashMap<(String, String), Vec<RuleInfo>>,
    pub messages: HashMap<MessageSource, Vec<SiftMessage>>,
}

#[must_use]
pub fn seed() -> Seed {
    let queues = vec![
        queue("orders", 14, 2, 1, false),
        queue("payment-capture", 6, 0, 0, false),
        queue("billing-retry", 3, 4, 0, false),
        queue("session-work", 8, 0, 0, true),
        queue(PAYLOAD_LAB, 0, 0, 0, false),
    ];
    let topics = vec![topic("order-events", 3), topic("inventory-events", 2)];
    let order_subscriptions = vec![
        subscription("order-events", "fulfillment", 9, 1),
        subscription("order-events", "analytics", 18, 0),
        subscription("order-events", "notifications", 4, 2),
    ];
    let subscriptions = HashMap::from([
        ("order-events".to_owned(), order_subscriptions),
        (
            "inventory-events".to_owned(),
            vec![
                subscription("inventory-events", "allocation", 7, 0),
                subscription("inventory-events", "replenishment", 2, 1),
            ],
        ),
    ]);
    let mut rules = HashMap::new();
    for (topic, subscriptions) in &subscriptions {
        for subscription in subscriptions {
            let name = &subscription.properties.name;
            rules.insert(
                (topic.clone(), name.clone()),
                vec![rule(topic, name, "$Default", RuleFilter::True)],
            );
        }
    }
    rules.insert(
        ("order-events".to_owned(), "analytics".to_owned()),
        vec![
            rule(
                "order-events",
                "analytics",
                "completed-orders",
                RuleFilter::Sql {
                    expression: "eventType = 'order.completed'".to_owned(),
                },
            ),
            rule(
                "order-events",
                "analytics",
                "high-value",
                RuleFilter::Sql {
                    expression: "total >= 500".to_owned(),
                },
            ),
        ],
    );
    let mut notifications = RuleFilter::empty_correlation();
    if let RuleFilter::Correlation {
        properties,
        property_types,
        ..
    } = &mut notifications
    {
        properties.push(("schemaVersion".into(), "3".into()));
        property_types.insert("schemaVersion".into(), CorrelationPropertyType::Int);
    }
    rules.insert(
        ("order-events".to_owned(), "notifications".to_owned()),
        vec![rule(
            "order-events",
            "notifications",
            "schema-v3",
            notifications,
        )],
    );
    Seed {
        queues,
        topics,
        subscriptions,
        rules,
        messages: seed_messages(),
    }
}

fn seed_messages() -> HashMap<MessageSource, Vec<SiftMessage>> {
    let mut messages: HashMap<_, Vec<_>> = [
        (MessageSource::main(queue_path("orders")), 1..=12),
        (
            MessageSource::main(queue_path("payment-capture")),
            101..=106,
        ),
        (MessageSource::main(queue_path("billing-retry")), 201..=203),
        (MessageSource::main(queue_path("session-work")), 301..=308),
        (
            MessageSource::main(order_subscription("fulfillment")),
            401..=409,
        ),
        (
            MessageSource::main(order_subscription("analytics")),
            501..=518,
        ),
        (
            MessageSource::main(order_subscription("notifications")),
            601..=604,
        ),
        (MessageSource::dead_letter(queue_path("orders")), 701..=702),
        (
            MessageSource::dead_letter(queue_path("billing-retry")),
            711..=714,
        ),
        (
            MessageSource::dead_letter(order_subscription("fulfillment")),
            721..=721,
        ),
    ]
    .into_iter()
    .map(|(source, sequences)| {
        let rows = sequences
            .map(|seq| sample_message(seq, source.entity.name(), source.is_dead_letter()))
            .collect();
        (source, rows)
    })
    .collect();

    for (entity, sequence) in [
        (queue_path("orders"), 801),
        (order_subscription("fulfillment"), 802),
    ] {
        let mut row = sample_message(sequence, entity.name(), true);
        row.dead_letter_reason = Some("Forwarding destination unavailable".to_owned());
        row.dead_letter_error_description = None;
        messages.insert(
            MessageSource {
                entity,
                sub_queue: MessageSubQueue::TransferDeadLetter,
            },
            vec![row],
        );
    }
    for (queue, sequence) in [("billing-retry", 203), ("session-work", 307)] {
        if let Some(row) = messages
            .get_mut(&MessageSource::main(queue_path(queue)))
            .and_then(|rows| rows.iter_mut().find(|row| row.sequence_number == sequence))
        {
            row.state = MessageState::Deferred;
        }
    }
    fixtures::seed_payload_lab(&mut messages);
    messages
}

fn queue_path(name: &str) -> EntityPath {
    EntityPath::Queue(name.to_owned())
}

fn order_subscription(name: &str) -> EntityPath {
    EntityPath::Subscription {
        topic: "order-events".to_owned(),
        name: name.to_owned(),
    }
}

#[must_use]
pub fn event(index: u64, sequence: i64) -> (MessageSource, SiftMessage) {
    let entity = match index % 5 {
        0 | 3 => queue_path("orders"),
        1 => queue_path("payment-capture"),
        2 => order_subscription("fulfillment"),
        _ => order_subscription("analytics"),
    };
    let dead_letter = index > 0 && index.is_multiple_of(11);
    let message = sample_message(sequence, entity.name(), dead_letter);
    let source = if dead_letter {
        MessageSource::dead_letter(entity)
    } else {
        MessageSource::main(entity)
    };
    (source, message)
}

#[must_use]
pub fn peek(
    messages: &HashMap<MessageSource, Vec<SiftMessage>, impl BuildHasher>,
    source: &MessageSource,
    from_sequence: Option<i64>,
    limit: u32,
) -> Vec<SiftMessage> {
    let mut rows: Vec<_> = messages
        .get(source)
        .into_iter()
        .flatten()
        .filter(|message| from_sequence.is_none_or(|seq| message.sequence_number >= seq))
        .collect();
    rows.sort_unstable_by_key(|row| row.sequence_number);
    rows.into_iter()
        .take(limit as usize)
        .cloned()
        .map(|mut row| {
            row.lock_token = None;
            row.locked_until = None;
            row
        })
        .collect()
}

#[must_use]
pub fn runtime_for(
    messages: &HashMap<MessageSource, Vec<SiftMessage>, impl BuildHasher>,
    entity: &EntityPath,
) -> EntityRuntimeInfo {
    fn count(count: usize) -> i64 {
        i64::try_from(count).unwrap_or(i64::MAX)
    }

    let main = messages.get(&MessageSource::main(entity.clone()));
    let (scheduled, active) = main.map_or((0, 0), |rows| {
        let scheduled = rows
            .iter()
            .filter(|row| row.state == MessageState::Scheduled)
            .count();
        (count(scheduled), count(rows.len() - scheduled))
    });
    let dead_letter = messages
        .get(&MessageSource::dead_letter(entity.clone()))
        .map_or(0, |rows| count(rows.len()));
    let transfer_dead_letter = messages
        .get(&MessageSource {
            entity: entity.clone(),
            sub_queue: MessageSubQueue::TransferDeadLetter,
        })
        .map_or(0, |rows| count(rows.len()));
    runtime(active, dead_letter, scheduled, transfer_dead_letter)
}

fn queue(
    name: &str,
    active: i64,
    dead_letter: i64,
    scheduled: i64,
    requires_session: bool,
) -> QueueInfo {
    QueueInfo {
        properties: QueueProperties {
            name: name.to_owned(),
            requires_session,
            user_metadata: Some("Managed by the sift browser simulation".to_owned()),
            ..QueueProperties::default()
        },
        runtime: runtime(active, dead_letter, scheduled, 0),
    }
}

fn topic(name: &str, subscription_count: i64) -> TopicInfo {
    TopicInfo {
        properties: TopicProperties {
            name: name.to_owned(),
            support_ordering: true,
            user_metadata: Some("Demo event stream".to_owned()),
            ..TopicProperties::default()
        },
        subscription_count,
        size_in_bytes: 184_320,
        scheduled_message_count: 1,
        missing: sift_mgmt::model::MissingTopicFields::default(),
        created_at: Some(datetime!(2025-11-03 09:30 UTC)),
        updated_at: Some(datetime!(2026-07-24 16:00 UTC)),
        accessed_at: Some(datetime!(2026-07-24 16:04 UTC)),
    }
}

fn subscription(topic: &str, name: &str, active: i64, dead_letter: i64) -> SubscriptionInfo {
    SubscriptionInfo {
        properties: SubscriptionProperties {
            topic: topic.to_owned(),
            name: name.to_owned(),
            requires_session: false,
            user_metadata: Some("Demo subscription".to_owned()),
            ..SubscriptionProperties::default()
        },
        runtime: runtime(active, dead_letter, 0, 0),
    }
}

#[must_use]
pub fn rule(topic: &str, subscription: &str, name: &str, filter: RuleFilter) -> RuleInfo {
    RuleInfo {
        properties: RuleProperties {
            topic: topic.to_owned(),
            subscription: subscription.to_owned(),
            name: name.to_owned(),
            filter,
            action: None,
        },
        created_at: Some(datetime!(2025-11-03 09:35 UTC)),
    }
}

fn runtime(active: i64, dead_letter: i64, scheduled: i64, transfer: i64) -> EntityRuntimeInfo {
    let count_details = MessageCountDetails {
        active,
        dead_letter,
        scheduled,
        transfer_dead_letter: Some(transfer),
        ..MessageCountDetails::default()
    };
    EntityRuntimeInfo {
        missing: sift_mgmt::model::MissingRuntimeFields::default(),
        message_count: count_details.total(),
        size_in_bytes: count_details.total() * 1_536,
        count_details,
        created_at: Some(datetime!(2025-11-03 09:30 UTC)),
        updated_at: Some(datetime!(2026-07-24 16:00 UTC)),
        accessed_at: Some(datetime!(2026-07-24 16:04 UTC)),
    }
}

#[must_use]
pub fn sample_message(sequence: i64, destination: &str, dead_letter: bool) -> SiftMessage {
    let event = match sequence.rem_euclid(4) {
        0 => "order.created",
        1 => "order.validated",
        2 => "order.allocated",
        _ => "order.completed",
    };
    let order = 1_000 + sequence.rem_euclid(97);
    let amount = 48 + sequence.rem_euclid(17) * 23;
    let body = format!(
        "{{\"eventType\":\"{event}\",\"orderId\":\"ORD-{order}\",\"destination\":\"{destination}\",\"total\":{amount},\"currency\":\"USD\"}}"
    );
    let enqueued =
        datetime!(2026-07-24 16:00 UTC) + time::Duration::seconds(sequence.rem_euclid(3_600));
    let scheduled = !dead_letter && sequence.rem_euclid(13) == 0;

    SiftMessage {
        sequence_number: sequence,
        message_id: Some(format!("msg-{sequence:06}")),
        subject: Some(event.to_owned()),
        content_type: Some("application/json".to_owned()),
        correlation_id: Some(format!("order-{order}")),
        session_id: (destination == "session-work").then(|| SEEDED_SESSION.to_owned()),
        partition_key: (destination == "session-work").then(|| SEEDED_SESSION.to_owned()),
        reply_to_session_id: Some(format!("order-{order}-reply")),
        reply_to: None,
        to: Some(destination.to_owned()),
        enqueued_time: Some(enqueued),
        expires_at: Some(enqueued + time::Duration::days(14)),
        scheduled_enqueue_time: scheduled.then(|| enqueued + time::Duration::minutes(15)),
        enqueued_sequence_number: dead_letter.then_some(sequence),
        time_to_live: Some(Duration::from_hours(336)),
        delivery_count: Some(if dead_letter { 10 } else { 0 }),
        state: if scheduled {
            MessageState::Scheduled
        } else {
            MessageState::Active
        },
        lock_token: None,
        locked_until: None,
        dead_letter_reason: dead_letter.then(|| "MaxDeliveryCountExceeded".to_owned()),
        dead_letter_error_description: dead_letter
            .then(|| "The simulated handler exhausted its retry policy.".to_owned()),
        dead_letter_source: dead_letter.then(|| destination.to_owned()),
        broker_ids: None,
        application_properties: vec![
            ("tenant".to_owned(), "northstar".into()),
            ("region".to_owned(), "westus2".into()),
            ("schemaVersion".to_owned(), PropertyValue::Int(3)),
        ],
        body: decode(body.into_bytes()),
    }
}
