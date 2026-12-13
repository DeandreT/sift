use super::*;
use azservicebus::ServiceBusSessionReceiverOptions;
use fe2o3_amqp::types::definitions::Fields;
use fe2o3_amqp::types::primitives::{Binary, OrderedMap};

const SESSION: &str = "fixture-session";
const RAW: &[u8] = &[0, 0xff, 0x80];

#[tokio::test]
async fn held_receiver_distinguishes_null_empty_and_binary_on_the_wire() {
    let (listener, addr) = listener().await;
    let credential = Arc::new(RecordingCredential::new());
    let expiry = credential.expiry;
    let initial =
        OffsetDateTime::now_utc().replace_nanosecond(0).unwrap() + time::Duration::minutes(2);
    let distinct = initial - time::Duration::minutes(3);
    let renewed = initial + time::Duration::minutes(1);
    let entity = format!("amqp://{addr}/{QUEUE}");
    let (done, finished) = tokio::sync::oneshot::channel();
    let peer = async {
        let (_connection, mut session, mut cbs) = CbsPeer::accept(listener).await;
        cbs.reply(&[&entity], INITIAL_TOKEN, expiry, 202).await;
        let attach = session
            .next_incoming_attach()
            .await
            .expect("session receiver attach");
        let link_name = attach.name.clone();
        let mut props = Fields::new();
        props.insert(
            "com.microsoft:locked-until-utc".into(),
            Value::Timestamp(Timestamp::from(initial)),
        );
        let LinkEndpoint::Sender(mut delivery_link) = LinkAcceptor::builder()
            .properties(props)
            .build()
            .accept_incoming_attach(attach, &mut session)
            .await
            .expect("session attach")
        else {
            panic!("expected receiver attach");
        };
        cbs.reply(
            &[&format!("{entity}/$management")],
            INITIAL_TOKEN,
            expiry,
            202,
        )
        .await;
        let node = format!("{QUEUE}/$management");
        let mut ordinary_requests = accept_receiver(&mut session, &node).await;
        let mut ordinary_replies = accept_sender(&mut session, &node).await;
        cbs.reply(
            &[&format!("{entity}/$management")],
            INITIAL_TOKEN,
            expiry,
            202,
        )
        .await;
        let mut requests = accept_receiver(&mut session, &node).await;
        let mut replies = accept_sender(&mut session, &node).await;
        exchange_state_requests(&mut requests, &mut replies, &link_name).await;
        exchange_session_deadlines(
            &mut delivery_link,
            &mut ordinary_requests,
            &mut ordinary_replies,
            initial,
            distinct,
            renewed,
        )
        .await;
        finished
            .await
            .expect("client verified the state operations");
    };
    timeout(BOUND, async {
        tokio::join!(
            peer,
            exercise_held_receiver(addr, credential, done, [initial, distinct, renewed])
        )
    })
    .await
    .expect("complete wire exchange");
}

async fn exchange_session_deadlines(
    deliveries: &mut Sender,
    requests: &mut Receiver,
    replies: &mut Sender,
    initial: OffsetDateTime,
    distinct: OffsetDateTime,
    renewed: OffsetDateTime,
) {
    for (id, deadline) in [(1_u8, initial), (2, distinct)] {
        let message = Message::builder()
            .properties(Properties::builder().group_id(SESSION.to_owned()).build())
            .delivery_annotations(
                DeliveryAnnotations::builder()
                    .insert("x-opt-lock-token", Value::Uuid([id; 16].into()))
                    .build(),
            )
            .message_annotations(
                MessageAnnotations::builder()
                    .insert("x-opt-sequence-number", i64::from(id))
                    .insert("x-opt-locked-until", Value::Timestamp(deadline.into()))
                    .build(),
            )
            .data(PAYLOAD.as_bytes())
            .build();
        drop(
            deliveries
                .send_batchable(message)
                .await
                .expect("held delivery"),
        );
    }
    let request = requests
        .recv::<OrderedMap<String, Value>>()
        .await
        .expect("lease renewal");
    assert_eq!(
        request
            .message()
            .application_properties
            .as_ref()
            .unwrap()
            .get("operation"),
        Some(&SimpleValue::from("com.microsoft:renew-session-lock"))
    );
    let id = request
        .message()
        .properties
        .as_ref()
        .unwrap()
        .message_id
        .clone()
        .unwrap();
    requests.accept(&request).await.unwrap();
    replies
        .send(
            Message::builder()
                .properties(Properties::builder().correlation_id(id).build())
                .application_properties(
                    ApplicationProperties::builder()
                        .insert("status-code", 200_u16)
                        .build(),
                )
                .value(OrderedMap::from_iter([(
                    "expiration".to_owned(),
                    Timestamp::from(renewed),
                )]))
                .build(),
        )
        .await
        .expect("renewal reply");
}

async fn exchange_state_requests(requests: &mut Receiver, replies: &mut Sender, link_name: &str) {
    let mut previous = None;
    for (expected_write, response_value, status) in [
        (None, Some(Value::Null), 200),
        (Some(Value::Binary(Binary::from(Vec::new()))), None, 200),
        (None, Some(Value::Binary(Binary::from(Vec::new()))), 200),
        (Some(Value::Binary(Binary::from(RAW.to_vec()))), None, 200),
        (None, Some(Value::Binary(Binary::from(RAW.to_vec()))), 200),
        (Some(Value::Null), None, 500),
        (None, Some(Value::Binary(Binary::from(RAW.to_vec()))), 200),
        (Some(Value::Null), None, 200),
        (None, None, 200),
    ] {
        let request = requests
            .recv::<OrderedMap<String, Value>>()
            .await
            .expect("session state request");
        let properties = request
            .message()
            .application_properties
            .as_ref()
            .expect("application properties");
        let operation = if expected_write.is_some() {
            "com.microsoft:set-session-state"
        } else {
            "com.microsoft:get-session-state"
        };
        assert_eq!(
            properties.get("operation"),
            Some(&SimpleValue::from(operation))
        );
        assert_eq!(
            properties.get("associated-link-name"),
            Some(&SimpleValue::from(link_name))
        );
        assert_eq!(
            request.body().get("session-id"),
            Some(&Value::from(SESSION))
        );
        assert_eq!(request.body().get("session-state"), expected_write.as_ref());
        let correlation = request
            .message()
            .properties
            .as_ref()
            .and_then(|p| p.message_id.clone())
            .expect("request id");
        requests.accept(&request).await.expect("accept request");
        if status == 500 {
            // The old read's 200 arrives before the write's actual failure.
            reply_state(
                replies,
                previous.take().expect("earlier read"),
                200,
                Some(Value::Null),
            )
            .await;
        }
        reply_state(replies, correlation.clone(), status, response_value).await;
        previous = Some(correlation);
    }
}

async fn reply_state(
    replies: &mut Sender,
    correlation: fe2o3_amqp::types::messaging::MessageId,
    status: u16,
    value: Option<Value>,
) {
    let mut response = OrderedMap::<String, Value>::new();
    if let Some(value) = value {
        response.insert("session-state".into(), value);
    }
    replies
        .send(
            Message::builder()
                .properties(Properties::builder().correlation_id(correlation).build())
                .application_properties(
                    ApplicationProperties::builder()
                        .insert("status-code", status)
                        .build(),
                )
                .value(response)
                .build(),
        )
        .await
        .expect("session state response");
}

async fn exercise_held_receiver(
    addr: SocketAddr,
    credential: Arc<RecordingCredential>,
    done: tokio::sync::oneshot::Sender<()>,
    deadlines: [OffsetDateTime; 3],
) {
    let client = async {
        let mut runtime = runtime(addr, credential).await;
        let receiver = runtime
            .client
            .accept_session_for_queue(QUEUE, SESSION, ServiceBusSessionReceiverOptions::default())
            .await
            .expect("native SDK held receiver");
        let target = SessionStateTarget {
            ns: uuid::Uuid::new_v4(),
            source: MessageSource {
                entity: EntityPath::Queue(QUEUE.into()),
                sub_queue: crate::bridge::MessageSubQueue::Main,
            },
            lease_id: uuid::Uuid::new_v4(),
            session_id: SESSION.into(),
        };
        runtime.sessions.insert(
            target.source.clone(),
            HeldSession {
                lease_id: target.lease_id,
                receiver,
                state: SessionState::Unavailable,
                locked: HashMap::new(),
                messages: Vec::new(),
            },
        );
        let stale = SessionStateTarget {
            lease_id: uuid::Uuid::new_v4(),
            ..target.clone()
        };
        assert!(
            runtime
                .session_state(&stale, Some(SessionStateChange::Clear))
                .await
                .is_err()
        );
        let wrong_id = SessionStateTarget {
            session_id: "different-session".into(),
            ..target.clone()
        };
        assert!(
            runtime
                .session_state(&wrong_id, Some(SessionStateChange::Clear))
                .await
                .is_err()
        );
        let empty = SessionState::Present([].as_slice().into());
        let binary = SessionState::Present(RAW.into());
        for (change, state) in [
            (None, SessionState::Missing),
            (
                Some(SessionStateChange::Set([].as_slice().into())),
                empty.clone(),
            ),
            (None, empty),
            (Some(SessionStateChange::Set(RAW.into())), binary.clone()),
            (None, binary.clone()),
        ] {
            assert_eq!(
                runtime
                    .session_state(&target, change)
                    .await
                    .expect("session state"),
                state
            );
        }
        assert!(
            runtime
                .session_state(&target, Some(SessionStateChange::Clear))
                .await
                .expect_err("the old read did not confirm the clear")
                .outcome_unknown
        );
        assert_eq!(
            runtime
                .session_state(&target, None)
                .await
                .expect("read after failure"),
            binary
        );
        assert_eq!(
            runtime
                .session_state(&target, Some(SessionStateChange::Clear))
                .await
                .expect("clear"),
            SessionState::Missing
        );
        assert_eq!(
            runtime
                .session_state(&target, None)
                .await
                .expect("read unset state"),
            SessionState::Missing
        );
        verify_session_deadlines(&mut runtime, &target, deadlines).await;
        runtime
    };
    let _runtime = client.await;
    done.send(()).expect("peer is listening");
}

async fn verify_session_deadlines(
    runtime: &mut SbRuntime,
    target: &SessionStateTarget,
    [initial, distinct, renewed]: [OffsetDateTime; 3],
) {
    let held = Box::pin(runtime.receive_session(
        &target.source,
        target.lease_id,
        2,
        Vec::new(),
        BOUND,
        true,
    ))
    .await
    .expect("receive two session deliveries");
    assert_eq!(held.locked_until, initial);
    assert_eq!(held.messages[0].locked_until, Some(initial));
    assert_eq!(held.messages[1].locked_until, Some(distinct));
    let after = Box::pin(runtime.renew_session(&target.source, target.lease_id, None))
        .await
        .expect("renew the shared session lease");
    assert_eq!(after.locked_until, renewed);
    assert_eq!(after.messages[0].locked_until, Some(renewed));
    assert_eq!(after.messages[1].locked_until, Some(distinct));
    let expired = after.messages[1].lock_token.as_deref().unwrap();
    let error = Box::pin(runtime.settle_session(
        &target.source,
        target.lease_id,
        expired,
        crate::Disposition::Complete,
    ))
    .await
    .unwrap_err();
    assert_eq!(error.message, "the message lock expired");
}
