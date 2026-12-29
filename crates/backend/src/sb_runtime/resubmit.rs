use azservicebus::{ServiceBusMessage, ServiceBusSender};
use fe2o3_amqp_types::messaging::{Body, Header, Message};
use fe2o3_amqp_types::primitives::Value;

use crate::bridge::{BackendError, ReplayOutcome};
use crate::{ReplayMode, ReplayPatch};

/// Build a fresh send from the wire message, not from the UI's text projection.
pub(super) fn copy_message(
    raw: &Message<Body<Value>>,
) -> Result<(ServiceBusMessage, String), BackendError> {
    build_copy(raw, None)
}

fn build_copy(
    raw: &Message<Body<Value>>,
    replacement: Option<&str>,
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
        body: replacement.map_or_else(
            || sections[0].clone(),
            |text| fe2o3_amqp_types::messaging::Data(text.as_bytes().to_vec().into()),
        ),
        // The new send must not inherit the source's broker annotations or lock.
        delivery_annotations: None,
        message_annotations: None,
        footer: None,
    });
    if let Some(key) = super::properties::partition_key(raw.message_annotations.as_ref()) {
        copy.set_partition_key(Some(key)).map_err(|error| {
            BackendError::new(format!(
                "Cannot preserve the partition key on replay. The original message was not completed: {error}"
            ))
        })?;
    }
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

#[derive(Debug)]
pub(super) enum RoutePublishError {
    Rejected(String),
    Unconfirmed(String),
}

pub(super) async fn send_route(
    sender: &mut ServiceBusSender,
    outgoing: ServiceBusMessage,
) -> Result<(), RoutePublishError> {
    sender.send_message(outgoing).await.map_err(|error| {
        let reason = error.to_string();
        // azservicebus 0.25.1 wraps the explicit AMQP outcome in a private
        // error type. Match its exact prefix; all other errors stay uncertain.
        if let Some(details) = reason.strip_prefix("Rejceted: Rejected ") {
            RoutePublishError::Rejected(details.to_owned())
        } else {
            RoutePublishError::Unconfirmed(reason)
        }
    })
}

pub(super) fn patched_copy(
    raw: &Message<Body<Value>>,
    patch: &ReplayPatch,
    selection: &crate::ReplaySelection,
) -> Result<(ServiceBusMessage, String), BackendError> {
    let Body::Data(sections) = &raw.body else {
        return Err(unsupported_body());
    };
    if sections.len() != 1 {
        return Err(unsupported_body());
    }
    let replacement = patch
        .replacement(selection, &sections[0].0)
        .map_err(BackendError::new)?;
    let (mut copy, id) = build_copy(raw, replacement)?;
    if let Some(subject) = &patch.subject {
        copy.set_subject(Some(subject.clone()));
    }
    if let Some(content_type) = &patch.content_type {
        copy.set_content_type(Some(content_type.clone()));
    }
    if let Some(correlation_id) = &patch.correlation_id {
        copy.set_correlation_id(Some(correlation_id.clone()));
    }
    if let Some(ttl_ms) = patch.ttl_ms {
        copy.set_time_to_live(Some(std::time::Duration::from_millis(u64::from(ttl_ms))))
            .map_err(|error| BackendError::new(error.to_string()))?;
    }
    for (key, value) in &patch.application_properties {
        let value = super::properties::to_amqp(value)
            .ok_or_else(|| BackendError::new(format!("Cannot override property {key:?}.")))?;
        copy.application_properties_mut()
            .get_or_insert_with(Default::default)
            .0
            .insert(key.clone(), value);
    }
    Ok((copy, id))
}

/// A single attempt. The fallback receipt records what a supervising worker
/// can truthfully report if this task stops inside either transport operation.
pub(super) async fn route_delivery(
    destination_id: String,
    mode: ReplayMode,
    publish: impl Future<Output = Result<(), RoutePublishError>>,
    complete: impl AsyncFnOnce() -> Result<Option<bool>, BackendError>,
    mut fallback: impl FnMut(ReplayOutcome) -> bool,
) -> ReplayOutcome {
    let uncertain = |reason| ReplayOutcome::PublishUncertain {
        destination_id: destination_id.clone(),
        reason,
        original_lock_retained: mode == ReplayMode::Copy,
    };
    if !fallback(uncertain(
        "Replay stopped while sending to the destination.".into(),
    )) {
        return ReplayOutcome::Failed {
            reason: "Replay stopped before publication.".into(),
        };
    }
    match publish.await {
        Err(RoutePublishError::Rejected(reason)) => {
            return ReplayOutcome::Rejected {
                destination_id,
                reason,
            };
        }
        Err(RoutePublishError::Unconfirmed(reason)) => return uncertain(reason),
        Ok(()) => {}
    }
    if mode == ReplayMode::Copy {
        return ReplayOutcome::Copied { destination_id };
    }
    let incomplete = |reason| ReplayOutcome::PublishedNotCompleted {
        destination_id: destination_id.clone(),
        reason,
        source_receiver_lost: false,
    };
    if !fallback(incomplete(
        "Replay stopped before source completion was confirmed.".into(),
    )) {
        return ReplayOutcome::Published {
            destination_id,
            completion_requested: false,
        };
    }
    match complete().await {
        Ok(Some(true)) => ReplayOutcome::Completed { destination_id },
        Ok(Some(false)) => ReplayOutcome::Published {
            destination_id,
            completion_requested: true,
        },
        Ok(None) => ReplayOutcome::Published {
            destination_id,
            completion_requested: false,
        },
        Err(error) => incomplete(error.message),
    }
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
    use fe2o3_amqp_types::messaging::{AmqpValue, ApplicationProperties, Data, MessageAnnotations};
    use fe2o3_amqp_types::primitives::SimpleValue;

    #[test]
    fn wire_copy_removes_dead_letter_properties_but_preserves_typed_values() {
        let mut app = ApplicationProperties::default();
        app.0.insert("attempt".into(), SimpleValue::Int(3));
        app.0.insert("DeadLetterReason".into(), "test seed".into());
        let mut annotations = MessageAnnotations::default();
        annotations.insert("x-opt-partition-key".into(), Value::String("east".into()));
        annotations.insert("x-opt-enqueue-sequence-number".into(), Value::Long(7));
        let raw = Message::builder()
            .data(vec![0, 255, 76])
            .build()
            .map_body(|data| Body::Data(vec![data].into()));
        let raw = Message {
            application_properties: Some(app),
            message_annotations: Some(annotations),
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
        assert_eq!(copy.partition_key(), Some("east"));
        assert_eq!(
            copy.raw_amqp_message()
                .message_annotations
                .as_ref()
                .unwrap()
                .len(),
            1
        );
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
    fn correction_preview_requires_exactly_one_original_data_section() {
        let mut row = crate::demo::sample_message(10, "orders", true);
        let selection = crate::ReplaySelection {
            sequence_number: row.sequence_number,
            lock_token: "held".into(),
        };
        row.lock_token = Some(selection.lock_token.clone());
        let mut patch = ReplayPatch::default();
        for body in [
            Body::Empty,
            Body::Data(vec![Data(vec![65].into()), Data(vec![66].into())].into()),
        ] {
            row.broker_ids = Some(Box::new(super::super::broker_ids(None, &body)));
            row.body = super::super::decoded_body(None, &body);
            assert!(crate::correction::editable(&row).is_none());
            assert!(patch.review_body(&selection, &row, Some("fixed")).is_err());
            assert!(patch.review_body(&selection, &row, None).is_err());
        }
        let empty_data = Body::Data(vec![Data(Vec::new().into())].into());
        row.broker_ids = Some(Box::new(super::super::broker_ids(None, &empty_data)));
        row.body = super::super::decoded_body(Some(&[]), &empty_data);
        assert!(patch.review_body(&selection, &row, Some("fixed")).is_ok());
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

    #[tokio::test]
    async fn routed_copy_and_move_only_complete_after_confirmed_publish() {
        use std::cell::Cell;

        let calls = Cell::new(0);
        let mut fallback = None;
        let send = async |accepted| {
            calls.set(calls.get() + 1);
            if accepted {
                Ok(())
            } else {
                Err(RoutePublishError::Unconfirmed(
                    "injected publish timeout".into(),
                ))
            }
        };
        let complete = async || {
            assert_eq!(calls.get(), 1, "complete must follow a single publish");
            calls.set(calls.get() + 1);
            Err(BackendError::new("injected completion failure"))
        };
        let id = "fixture-id".to_owned();
        let uncertain = route_delivery(
            id.clone(),
            ReplayMode::Move,
            send(false),
            complete,
            |outcome| {
                fallback = Some(outcome);
                true
            },
        )
        .await;
        assert!(matches!(
            uncertain,
            ReplayOutcome::PublishUncertain {
                original_lock_retained: false,
                ..
            }
        ));
        assert!(matches!(
            fallback,
            Some(ReplayOutcome::PublishUncertain { .. })
        ));
        assert_eq!(calls.replace(0), 1);

        let incomplete = route_delivery(
            id.clone(),
            ReplayMode::Move,
            send(true),
            complete,
            |outcome| {
                fallback = Some(outcome);
                true
            },
        )
        .await;
        assert_eq!(
            incomplete,
            ReplayOutcome::PublishedNotCompleted {
                destination_id: id.clone(),
                reason: "injected completion failure".into(),
                source_receiver_lost: false,
            }
        );
        assert!(matches!(
            fallback,
            Some(ReplayOutcome::PublishedNotCompleted { .. })
        ));
        assert_eq!(calls.replace(0), 2);
        assert_eq!(
            route_delivery(
                id.clone(),
                ReplayMode::Move,
                send(true),
                async || Ok(None),
                |_| true,
            )
            .await,
            ReplayOutcome::Published {
                destination_id: id.clone(),
                completion_requested: false,
            }
        );
        assert_eq!(calls.replace(0), 1);
        assert_eq!(
            route_delivery(id.clone(), ReplayMode::Copy, send(true), complete, |_| true).await,
            ReplayOutcome::Copied { destination_id: id }
        );
        assert_eq!(calls.get(), 1, "Copy must not attempt completion");
    }

    #[tokio::test]
    async fn routed_move_distinguishes_a_lock_expiring_before_completion() {
        let outcome = route_delivery(
            "replay-id".into(),
            ReplayMode::Move,
            async { Ok(()) },
            async || Ok(None),
            |_| true,
        )
        .await;
        let effects = outcome.effects();
        assert_eq!(effects.publish, crate::ReplayPublishEffect::Confirmed);
        assert_eq!(effects.source, crate::ReplaySourceEffect::Untouched);
    }

    #[test]
    fn routed_patch_only_touches_explicit_fields() {
        let mut app = ApplicationProperties::default();
        app.0
            .insert("replace".into(), SimpleValue::String("3".into()));
        app.0.insert("keep".into(), SimpleValue::Bool(true));
        let mut raw = Message::builder()
            .data(vec![0, 255, 76])
            .build()
            .map_body(|data| Body::Data(vec![data].into()));
        raw.application_properties = Some(app);
        raw.properties = Some(
            fe2o3_amqp_types::messaging::Properties::builder()
                .correlation_id(fe2o3_amqp_types::messaging::MessageId::Ulong(42))
                .build(),
        );
        let patch = ReplayPatch {
            subject: Some("repaired".into()),
            ttl_ms: Some(30_000),
            application_properties: vec![(
                "replace".into(),
                sift_core::message::PropertyValue::Int(3),
            )],
            ..ReplayPatch::default()
        };
        let selection = crate::ReplaySelection {
            sequence_number: 10,
            lock_token: "held".into(),
        };
        let (outgoing, _) = patched_copy(&raw, &patch, &selection).unwrap();
        let wire = outgoing.raw_amqp_message();
        let before = raw.application_properties.as_ref().unwrap();
        let after = wire.application_properties.as_ref().unwrap();
        assert_eq!(
            before.0.get("replace"),
            Some(&SimpleValue::String("3".into()))
        );
        assert_eq!(after.0.get("replace"), Some(&SimpleValue::Int(3)));
        assert_eq!(after.0.get("keep"), Some(&SimpleValue::Bool(true)));
        assert_eq!(outgoing.subject(), Some("repaired"));
        assert_eq!(
            outgoing.time_to_live(),
            Some(std::time::Duration::from_secs(30))
        );
        assert_eq!(outgoing.body(), &[0, 255, 76]);
        assert_eq!(
            wire.properties.as_ref().unwrap().correlation_id,
            Some(fe2o3_amqp_types::messaging::MessageId::Ulong(42))
        );
    }

    #[tokio::test]
    async fn replay_stop_prevents_the_next_wire_phase() {
        let calls = std::cell::Cell::new(0);
        for allowed in [0, 1] {
            calls.set(0);
            let mut phases = 0;
            let outcome = route_delivery(
                "fixture-id".into(),
                ReplayMode::Move,
                async {
                    calls.set(calls.get() + 1);
                    Ok(())
                },
                async || {
                    calls.set(calls.get() + 1);
                    Ok(Some(true))
                },
                |_| {
                    phases += 1;
                    phases <= allowed
                },
            )
            .await;
            assert_eq!(calls.get(), allowed);
            assert!(matches!(
                (allowed, outcome),
                (0, ReplayOutcome::Failed { .. })
                    | (
                        1,
                        ReplayOutcome::Published {
                            completion_requested: false,
                            ..
                        }
                    )
            ));
        }
    }
}
