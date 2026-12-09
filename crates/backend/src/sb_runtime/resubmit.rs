use azservicebus::{
    ServiceBusMessage, ServiceBusReceivedMessage, ServiceBusReceiver, ServiceBusSender,
};
use fe2o3_amqp_types::messaging::{Body, Header, Message};
use fe2o3_amqp_types::primitives::Value;

use crate::bridge::{BackendError, ReplayOutcome};

/// Build a fresh send from the wire message, not from the UI's text projection.
pub(super) fn copy_message(
    raw: &Message<Body<Value>>,
) -> Result<(ServiceBusMessage, String), BackendError> {
    let Body::Data(sections) = &raw.body else {
        return Err(unsupported_body());
    };
    if sections.len() != 1 {
        return Err(unsupported_body());
    }
    let mut properties = raw.properties.clone();
    if let Some(properties) = &mut properties {
        properties.user_id = None;
        properties.absolute_expiry_time = None;
    }
    let mut application_properties = raw.application_properties.clone();
    if let Some(application_properties) = &mut application_properties {
        application_properties.0.as_inner_mut().retain(|key, _| {
            !matches!(
                key.as_str(),
                "DeadLetterReason" | "DeadLetterErrorDescription" | "DeadLetterSource"
            )
        });
    }

    let mut copy = ServiceBusMessage::from_raw_amqp_message(Message {
        header: raw.header.as_ref().map(|header| Header {
            first_acquirer: false,
            delivery_count: 0,
            ..header.clone()
        }),
        properties,
        application_properties,
        body: sections[0].clone(),
        // The new send must not inherit the source's broker annotations or lock.
        delivery_annotations: None,
        message_annotations: None,
        footer: None,
    });
    // Reusing the original ID can make the broker silently drop the new send.
    let id = uuid::Uuid::new_v4().to_string();
    copy.set_message_id(&id)
        .map_err(|e| BackendError::new(format!("could not assign resubmit message ID: {e}")))?;
    Ok((copy, id))
}

pub(super) async fn send_copy(
    sender: &mut ServiceBusSender,
    outgoing: ServiceBusMessage,
) -> Result<(), BackendError> {
    sender.send_message(outgoing).await.map_err(|error| {
        BackendError::new(format!(
            "Resubmit publish was not confirmed; the original was not completed. Check the destination before retrying: {error}"
        ))
    })
}

pub(super) async fn source_contains(
    receiver: &mut ServiceBusReceiver,
    sequence: i64,
) -> Result<bool, BackendError> {
    let row = tokio::time::timeout(super::CLOSE_WAIT, receiver.peek_message(Some(sequence)))
        .await
        .map_err(|_| BackendError::new("The broker did not answer the dead-letter peek in time."))?
        .map_err(super::amqp_err)?;
    Ok(row.is_some_and(|row| row.sequence_number() == sequence))
}

pub(super) async fn complete_and_verify(
    receiver: &mut ServiceBusReceiver,
    original: &ServiceBusReceivedMessage,
    was_visible: bool,
) -> Result<bool, BackendError> {
    receiver
        .complete_message(original)
        .await
        .map_err(super::amqp_err)?;
    // The SDK queues an AMQP disposition; Ok doesn't mean the broker settled
    // it. Check that a previously visible original has disappeared from the
    // source. A broker whose peek hides locked messages can't confirm this.
    if !was_visible {
        return Ok(false);
    }
    if source_contains(receiver, original.sequence_number()).await? {
        return Err(BackendError::new(
            "The broker still showed the original after completion was requested.",
        ));
    }
    Ok(true)
}

pub(super) fn settlement_outcome(
    destination_id: String,
    settlement: Option<Result<bool, BackendError>>,
) -> ReplayOutcome {
    match settlement {
        None | Some(Ok(false)) => ReplayOutcome::Published {
            destination_id,
            completion_requested: settlement.is_some(),
        },
        Some(Ok(true)) => ReplayOutcome::Completed { destination_id },
        Some(Err(error)) => ReplayOutcome::Ambiguous {
            destination_id: Some(destination_id),
            publication_confirmed: true,
            reason: error.message,
        },
    }
}

fn unsupported_body() -> BackendError {
    BackendError::new(
        "Cannot resubmit this AMQP body without changing it. The original message was not completed.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use fe2o3_amqp_types::messaging::{AmqpValue, ApplicationProperties, Data};
    use fe2o3_amqp_types::primitives::SimpleValue;

    #[test]
    fn wire_copy_removes_dead_letter_properties_but_preserves_typed_values() {
        let mut app = ApplicationProperties::default();
        app.0.insert("attempt".into(), SimpleValue::Int(3));
        app.0.insert("DeadLetterReason".into(), "test seed".into());
        let raw = Message::builder()
            .data(vec![0, 255, 76])
            .build()
            .map_body(|data| Body::Data(vec![data].into()));
        let raw = Message {
            application_properties: Some(app),
            ..raw
        };
        let (copy, id) = copy_message(&raw).expect("single data section");
        assert_eq!(copy.message_id().expect("fresh id"), id);
        let props = copy
            .raw_amqp_message()
            .application_properties
            .as_ref()
            .expect("application properties");
        assert_eq!(props.0.get("attempt"), Some(&SimpleValue::Int(3)));
        assert!(!props.0.contains_key("DeadLetterReason"));
    }

    #[test]
    fn value_body_is_rejected_instead_of_sending_a_debug_preview() {
        let raw = Message::builder()
            .body(Body::Value(AmqpValue(Value::String(
                "not a preview".into(),
            ))))
            .build();
        let error = copy_message(&raw).expect_err("value bodies are not supported for sending");
        assert!(error.message.contains("not completed"));
    }

    #[test]
    fn multiple_data_sections_are_rejected_instead_of_truncated() {
        let raw = Message::builder()
            .body(Body::Data(
                vec![Data(vec![1].into()), Data(vec![2].into())].into(),
            ))
            .build();
        let error = copy_message(&raw).expect_err("the sender only supports one data section");
        assert!(error.message.contains("not completed"));
    }

    #[test]
    fn confirmed_publish_distinguishes_completion_from_expiry_and_uncertain_settlement() {
        let id = "replay-id".to_owned();
        assert_eq!(
            settlement_outcome(id.clone(), Some(Ok(true))),
            ReplayOutcome::Completed {
                destination_id: id.clone()
            }
        );
        assert_eq!(
            settlement_outcome(id.clone(), None),
            ReplayOutcome::Published {
                destination_id: id.clone(),
                completion_requested: false,
            }
        );
        assert_eq!(
            settlement_outcome(id.clone(), Some(Ok(false))),
            ReplayOutcome::Published {
                destination_id: id.clone(),
                completion_requested: true,
            }
        );
        assert_eq!(
            settlement_outcome(id.clone(), Some(Err(BackendError::new("lock lost")))),
            ReplayOutcome::Ambiguous {
                destination_id: Some(id),
                publication_confirmed: true,
                reason: "lock lost".into(),
            }
        );
    }
}
