use super::*;
use fe2o3_amqp::types::definitions::Fields;
use fe2o3_amqp::types::primitives::{Binary, OrderedMap};

const SESSION: &str = "fixture-session";
const RAW: &[u8] = &[0, 0xff, 0x80];

#[tokio::test]
async fn held_receiver_distinguishes_null_empty_and_binary_on_the_wire() {
    let (listener, addr) = listener().await;
    let credential = Arc::new(RecordingCredential::new());
    let entity = format!("amqp://{addr}/{QUEUE}");
    let (done, finished) = tokio::sync::oneshot::channel();
    let peer = async {
        let (_connection, mut session, mut cbs) = CbsPeer::accept(listener).await;
        cbs.reply(&[&entity], INITIAL_TOKEN, credential.expiry, 202)
            .await;
        let attach = session
            .next_incoming_attach()
            .await
            .expect("session receiver attach");
        let link_name = attach.name.clone();
        let mut props = Fields::new();
        props.insert(
            "com.microsoft:locked-until-utc".into(),
            Value::Timestamp(Timestamp::from(
                OffsetDateTime::now_utc() + time::Duration::minutes(2),
            )),
        );
        let LinkEndpoint::Sender(_delivery_link) = LinkAcceptor::builder()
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
            credential.expiry,
            202,
        )
        .await;
        let node = format!("{QUEUE}/$management");
        let mut requests = accept_receiver(&mut session, &node).await;
        let mut replies = accept_sender(&mut session, &node).await;
        for (expected_write, response_value) in [
            (None, Some(Value::Null)),
            (Some(Value::Binary(Binary::from(Vec::new()))), None),
            (None, Some(Value::Binary(Binary::from(Vec::new())))),
            (Some(Value::Binary(Binary::from(RAW.to_vec()))), None),
            (None, Some(Value::Binary(Binary::from(RAW.to_vec())))),
            (Some(Value::Null), None),
            (None, None),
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
                Some(&SimpleValue::from(link_name.as_str()))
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
            let mut response = OrderedMap::<String, Value>::new();
            if let Some(value) = response_value {
                response.insert("session-state".into(), value);
            }
            replies
                .send(
                    Message::builder()
                        .properties(Properties::builder().correlation_id(correlation).build())
                        .application_properties(
                            ApplicationProperties::builder()
                                .insert("status-code", 200_u16)
                                .build(),
                        )
                        .value(response)
                        .build(),
                )
                .await
                .expect("session state response");
        }
        finished
            .await
            .expect("client verified the state operations");
    };
    let client = async {
        let mut runtime = runtime(addr, Arc::clone(&credential)).await;
        let receiver = runtime
            .client
            .accept_session_for_queue(QUEUE, SESSION, Default::default())
            .await
            .expect("native SDK held receiver");
        let target = SessionStateTarget {
            ns: uuid::Uuid::new_v4(),
            source: MessageSource {
                entity: EntityPath::Queue(QUEUE.into()),
                dead_letter: false,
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
            (None, binary),
            (Some(SessionStateChange::Clear), SessionState::Missing),
            (None, SessionState::Missing),
        ] {
            assert_eq!(
                runtime
                    .session_state(&target, change)
                    .await
                    .expect("session state"),
                state
            );
        }
        done.send(()).expect("peer is listening");
        runtime
    };
    timeout(BOUND, async { tokio::join!(peer, client) })
        .await
        .expect("complete wire exchange");
}
