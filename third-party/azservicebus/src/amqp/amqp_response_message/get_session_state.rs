use fe2o3_amqp_management::{error::InvalidType, response::Response};
use fe2o3_amqp_types::{messaging::{AmqpValue, Body}, primitives::Binary};
use serde_amqp::Value;

use crate::amqp::management_constants::properties::SESSION_STATE;

pub(crate) struct GetSessionStateResponse {
    pub session_state: Option<Binary>,
}

impl Response for GetSessionStateResponse {
    const STATUS_CODE: u16 = 200;

    type Body = Body<Value>;

    type Error = super::ManagementError;

    fn decode_message(
        message: fe2o3_amqp_types::messaging::Message<Self::Body>,
    ) -> Result<Self, Self::Error> {
        let Body::Value(AmqpValue(Value::Map(mut map))) = message.body else {
            return Err(Self::Error::DecodeError(None));
        };
        let value = map.swap_remove(&Value::from(SESSION_STATE));
        let session_state = match value {
            Some(Value::Binary(bytes)) => Some(bytes),
            Some(Value::Null) | None => None,
            Some(_) => {
                return Err(InvalidType {
                    expected: "binary or null session-state".to_string(),
                    actual: "non-binary session-state".to_string(),
                }
                .into())
            }
        };

        Ok(Self { session_state })
    }
}
