use fe2o3_amqp_management::{error::InvalidType, response::Response};
use fe2o3_amqp_types::primitives::{Binary, OrderedMap};
use serde_amqp::Value;

use crate::amqp::management_constants::properties::SESSION_STATE;

type GetSessionStateResponseBody = OrderedMap<String, Value>;

pub(crate) struct GetSessionStateResponse {
    pub session_state: Option<Binary>,
}

impl Response for GetSessionStateResponse {
    const STATUS_CODE: u16 = 200;

    type Body = Option<GetSessionStateResponseBody>;

    type Error = super::ManagementError;

    fn decode_message(
        message: fe2o3_amqp_types::messaging::Message<Self::Body>,
    ) -> Result<Self, Self::Error> {
        let value = message
            .body
            .ok_or(Self::Error::DecodeError(None))?
            .swap_remove(SESSION_STATE);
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
