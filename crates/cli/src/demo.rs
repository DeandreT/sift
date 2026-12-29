use serde_json::Value;
use sift_backend::{EntityInfo, EntityPath, InspectedBody, InspectedMessage, demo};
use sift_core::{body::DecodedBody, message::SiftMessage};

use crate::args::{Listing, Read};
use crate::output::{ErrorKind, Failure};
use crate::records;

pub fn run(events: u32, read: Read) -> Result<Vec<Value>, Failure> {
    self::read(&seed(events), read)
}

pub(crate) fn seed(events: u32) -> demo::Seed {
    let mut seed = demo::seed();
    for index in 0..events {
        let (source, message) = demo::event(
            u64::from(index),
            demo::FIRST_EVENT_SEQUENCE + i64::from(index),
        );
        seed.messages.entry(source).or_default().push(message);
    }
    seed
}

pub(crate) fn read(seed: &demo::Seed, read: Read) -> Result<Vec<Value>, Failure> {
    match read {
        Read::List(listing) => Ok(list(seed, &listing)?
            .into_iter()
            .map(|info| entity_record(seed, info))
            .collect()),
        Read::Get(path) => Ok(vec![entity_record(seed, entity(seed, &path)?)]),
        Read::Peek {
            source,
            from_sequence,
            limit,
            include_payload,
        } => {
            // An existing source with no messages is a successful empty page.
            entity(seed, &source.entity)?;
            let rows = demo::peek(&seed.messages, &source, from_sequence, limit);
            if include_payload
                && rows.iter().map(|row| row.body.bytes.len()).sum::<usize>()
                    > records::MAX_BODY_BYTES
            {
                return Err(Failure::new(
                    ErrorKind::Failed,
                    "The page exceeds the payload budget; use a smaller limit.",
                ));
            }
            let rows: Vec<_> = rows
                .into_iter()
                .map(|row| project(row, include_payload))
                .collect();
            Ok(records::messages(&rows, &source, include_payload))
        }
    }
}

fn list(seed: &demo::Seed, listing: &Listing) -> Result<Vec<EntityInfo>, Failure> {
    Ok(match listing {
        Listing::Queues => seed.queues.iter().cloned().map(EntityInfo::Queue).collect(),
        Listing::Topics => seed.topics.iter().cloned().map(EntityInfo::Topic).collect(),
        Listing::Subscriptions(topic) => {
            entity(seed, &EntityPath::Topic(topic.clone()))?;
            seed.subscriptions
                .get(topic)
                .into_iter()
                .flatten()
                .cloned()
                .map(EntityInfo::Subscription)
                .collect()
        }
        Listing::Rules {
            topic,
            subscription,
        } => {
            entity(
                seed,
                &EntityPath::Subscription {
                    topic: topic.clone(),
                    name: subscription.clone(),
                },
            )?;
            seed.rules
                .get(&(topic.clone(), subscription.clone()))
                .into_iter()
                .flatten()
                .cloned()
                .map(EntityInfo::Rule)
                .collect()
        }
    })
}

pub(crate) fn entity(seed: &demo::Seed, path: &EntityPath) -> Result<EntityInfo, Failure> {
    match path {
        EntityPath::Queue(name) => seed
            .queues
            .iter()
            .find(|info| info.properties.name == *name)
            .cloned()
            .map(EntityInfo::Queue),
        EntityPath::Topic(name) => seed
            .topics
            .iter()
            .find(|info| info.properties.name == *name)
            .cloned()
            .map(EntityInfo::Topic),
        EntityPath::Subscription { topic, name } => seed
            .subscriptions
            .get(topic)
            .and_then(|items| items.iter().find(|info| info.properties.name == *name))
            .cloned()
            .map(EntityInfo::Subscription),
        EntityPath::Rule {
            topic,
            subscription,
            name,
        } => seed
            .rules
            .get(&(topic.clone(), subscription.clone()))
            .and_then(|items| items.iter().find(|info| info.properties.name == *name))
            .cloned()
            .map(EntityInfo::Rule),
    }
    .ok_or(Failure::new(
        ErrorKind::NotFound,
        "The demo entity does not exist.",
    ))
}

fn entity_record(seed: &demo::Seed, mut info: EntityInfo) -> Value {
    let path = info.path();
    match &mut info {
        EntityInfo::Queue(queue) => queue.runtime = demo::runtime_for(&seed.messages, &path),
        EntityInfo::Subscription(subscription) => {
            subscription.runtime = demo::runtime_for(&seed.messages, &path);
        }
        EntityInfo::Topic(_) | EntityInfo::Rule(_) => {}
    }
    records::entity(&info)
}

fn project(mut metadata: SiftMessage, include_payload: bool) -> InspectedMessage {
    let bytes = std::mem::replace(&mut metadata.body, DecodedBody::empty()).bytes;
    let body = if bytes.is_empty() {
        InspectedBody::Empty
    } else {
        InspectedBody::Data {
            size_bytes: bytes.len(),
            gzip_header: bytes.starts_with(&[0x1f, 0x8b]),
            payload: include_payload.then_some(bytes),
        }
    };
    InspectedMessage {
        data_digest: None,
        typed_message_id: metadata.message_id.clone().map(Into::into),
        typed_correlation_id: metadata.correlation_id.clone().map(Into::into),
        metadata,
        body,
    }
}
