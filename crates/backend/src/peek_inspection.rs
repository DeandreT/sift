//! Project one peek page without running the desktop's body renderer.

use azservicebus::ServiceBusPeekedMessage;
use fe2o3_amqp_types::messaging::{Body, MessageId};
use sift_core::body::DecodedBody;
use sift_core::message::{PropertyValue, SiftMessage};

use crate::bridge::{BackendError, MessageSource, NamespaceId, RequestId};
use crate::sb_runtime::peeked_with_body;

/// Headless consumer response; no receiver locks or rendered previews.
#[derive(Debug)]
pub struct InspectionPage {
    pub req: RequestId,
    pub ns: NamespaceId,
    pub source: MessageSource,
    pub from_seq: Option<i64>,
    pub result: Result<Vec<InspectedMessage>, InspectionError>,
}

#[derive(Debug)]
pub enum InspectionError {
    Broker(BackendError),
    PageSizeExceeded,
    PayloadBudgetExceeded,
}

#[derive(Debug)]
pub struct InspectedMessage {
    /// Shared broker metadata with its display-only body left empty.
    pub metadata: SiftMessage,
    pub body: InspectedBody,
    pub typed_message_id: Option<PropertyValue>,
    pub typed_correlation_id: Option<PropertyValue>,
}

#[derive(Debug)]
pub enum InspectedBody {
    Empty,
    Data {
        size_bytes: usize,
        gzip_header: bool,
        payload: Option<Vec<u8>>,
    },
    Value,
    Sequence,
}

pub(crate) fn project(
    rows: &[ServiceBusPeekedMessage],
    count: u32,
    payload_budget: Option<usize>,
) -> Result<Vec<InspectedMessage>, InspectionError> {
    if rows.len() > count as usize {
        return Err(InspectionError::PageSizeExceeded);
    }
    if let Some(budget) = payload_budget {
        let size = rows.iter().fold(0_usize, |total, row| {
            total.saturating_add(data_size(&row.raw_amqp_message().body))
        });
        if size > budget {
            return Err(InspectionError::PayloadBudgetExceeded);
        }
    }
    Ok(rows
        .iter()
        .map(|row| inspected(row, payload_budget.is_some()))
        .collect())
}

fn data_size(body: &Body<serde_amqp::Value>) -> usize {
    match body {
        Body::Data(sections) => sections.iter().fold(0_usize, |size, section| {
            size.saturating_add(section.0.len())
        }),
        _ => 0,
    }
}

fn inspected(row: &ServiceBusPeekedMessage, include_payload: bool) -> InspectedMessage {
    let raw = row.raw_amqp_message();
    let body = match &raw.body {
        Body::Data(sections) => {
            let mut bytes = sections
                .iter()
                .flat_map(|section| section.0.iter().copied());
            let gzip_header = bytes.next() == Some(0x1f) && bytes.next() == Some(0x8b);
            InspectedBody::Data {
                size_bytes: data_size(&raw.body),
                gzip_header,
                payload: include_payload.then(|| {
                    sections
                        .iter()
                        .flat_map(|section| section.0.iter().copied())
                        .collect()
                }),
            }
        }
        Body::Value(_) => InspectedBody::Value,
        Body::Sequence(_) => InspectedBody::Sequence,
        Body::Empty => InspectedBody::Empty,
    };
    let properties = raw.properties.as_ref();
    InspectedMessage {
        metadata: peeked_with_body(row, DecodedBody::empty()),
        body,
        typed_message_id: properties
            .and_then(|properties| properties.message_id.as_ref())
            .map(typed_id),
        typed_correlation_id: properties
            .and_then(|properties| properties.correlation_id.as_ref())
            .map(typed_id),
    }
}

fn typed_id(id: &MessageId) -> PropertyValue {
    match id {
        MessageId::Ulong(value) => PropertyValue::Ulong(*value),
        MessageId::Uuid(value) => PropertyValue::Uuid(uuid::Uuid::from_bytes(*value.as_ref())),
        MessageId::Binary(value) => PropertyValue::Binary(value.to_vec()),
        MessageId::String(value) => PropertyValue::String(value.clone()),
    }
}
