use fe2o3_amqp::link::DetachError;
use fe2o3_amqp_management::{error::Error, request::Request, response::Response, MgmtClient};
use fe2o3_amqp_types::messaging::{Body, Message, MessageId, Properties};
use serde_amqp::Value;
use tokio::sync::mpsc;

use super::amqp_cbs_link;

#[derive(Debug)]
pub(crate) struct AmqpManagementLink {
    identifier: u32,
    client: MgmtClient,
    cbs_command_sender: mpsc::Sender<amqp_cbs_link::Command>,
}

impl AmqpManagementLink {
    pub(crate) fn new(
        identifier: u32,
        client: MgmtClient,
        cbs_command_sender: mpsc::Sender<amqp_cbs_link::Command>,
    ) -> Self {
        Self {
            identifier,
            client,
            cbs_command_sender,
        }
    }

    pub(crate) fn client_mut(&mut self) -> &mut MgmtClient {
        &mut self.client
    }

    /// State replies can arrive after a cancellation. Do not decode a reply as
    /// the requested operation until the broker echoes its request ID.
    pub(crate) async fn call_state<R>(&mut self, request: R) -> Result<R::Response, Error>
    where
        R: Request,
        R::Response: Response<Body = Body<Value>, Error = Error>,
    {
        let id = MessageId::from(uuid::Uuid::new_v4().to_string());
        self.client
            .send_request(StateRequest { request, id: id.clone() })
            .await?
            .accepted_or_else(Error::NotAccepted)?;
        loop {
            let StateReply(reply) = self.client.recv_response::<StateReply>().await?;
            if reply.properties.as_ref().and_then(|p| p.correlation_id.as_ref()) == Some(&id) {
                return R::Response::from_message(reply);
            }
        }
    }

    pub(crate) async fn close(self) -> Result<(), DetachError> {
        let _ = self
            .cbs_command_sender
            .send(amqp_cbs_link::Command::RemoveAuthorizationRefresher(
                self.identifier,
            ))
            .await;
        self.client.close().await
    }
}

struct StateRequest<R> {
    request: R,
    id: MessageId,
}

impl<R: Request> Request for StateRequest<R> {
    const OPERATION: &'static str = R::OPERATION;
    type Body = R::Body;
    type Response = R::Response;

    fn into_message(self) -> Message<Self::Body> {
        let mut message = self.request.into_message();
        message.properties.get_or_insert_with(Properties::default).message_id = Some(self.id);
        message
    }

    fn encode_body(self) -> Self::Body {
        self.request.encode_body()
    }
}

struct StateReply(Message<Body<Value>>);

impl Response for StateReply {
    const STATUS_CODE: u16 = 200;
    type Body = Body<Value>;
    type Error = Error;

    fn decode_message(message: Message<Self::Body>) -> Result<Self, Error> {
        Ok(Self(message))
    }

    fn from_message(message: Message<Self::Body>) -> Result<Self, Error> {
        Ok(Self(message))
    }
}
