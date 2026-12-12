use std::sync::{Arc, Mutex};

use time::OffsetDateTime;

use crate::{HeldDelivery, MessageSource};
use sift_core::message::OutboundMessage;

#[derive(Debug)]
pub enum StatelessWrite {
    Schedule {
        message: Box<OutboundMessage>,
        at: OffsetDateTime,
    },
    CancelScheduled(i64),
    Resend {
        source: MessageSource,
        sequence: i64,
    },
    Complete {
        source: MessageSource,
        delivery: HeldDelivery,
    },
}

#[derive(Clone, Debug)]
pub enum StatelessReceipt {
    Scheduled(i64),
    Cancelled,
    Resent(String),
    Completed,
    Submitted,
    NotSent,
    Unknown { destination_id: Option<String> },
}

/// Stop an invocation before its first mutation or prove it may be in flight.
#[derive(Clone, Debug, Default)]
pub struct WritePhase(Arc<Mutex<Phase>>);

#[derive(Debug, Default)]
enum Phase {
    #[default]
    Ready,
    #[cfg(not(target_arch = "wasm32"))]
    InFlight(Option<String>),
    #[cfg(not(target_arch = "wasm32"))]
    Finished(StatelessReceipt),
    Stopped,
}

impl WritePhase {
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn begin(&self, destination_id: Option<&str>) -> bool {
        let mut phase = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !matches!(*phase, Phase::Ready) {
            return false;
        }
        *phase = Phase::InFlight(destination_id.map(str::to_owned));
        true
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn finish(&self, receipt: &StatelessReceipt) {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Phase::Finished(receipt.clone());
    }

    pub fn stop(&self) -> Option<StatelessReceipt> {
        let mut phase = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match &*phase {
            #[cfg(not(target_arch = "wasm32"))]
            Phase::InFlight(id) => Some(StatelessReceipt::Unknown {
                destination_id: id.clone(),
            }),
            #[cfg(not(target_arch = "wasm32"))]
            Phase::Finished(receipt) => Some(receipt.clone()),
            Phase::Ready | Phase::Stopped => {
                *phase = Phase::Stopped;
                None
            }
        }
    }
}
