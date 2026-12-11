//! Dashboard observations for the existing entity-list requests.

use std::collections::HashMap;

#[cfg(not(target_arch = "wasm32"))]
use sift_backend::RequestId;
use sift_mgmt::{QueueInfo, SubscriptionInfo, TopicInfo};
use time::OffsetDateTime;

use crate::state::Loadable;

#[derive(Debug, Default)]
pub(crate) struct NamespaceSamples {
    pub(crate) queues: ListObservation<QueueInfo>,
    pub(crate) topics: ListObservation<TopicInfo>,
    pub(crate) subscriptions: HashMap<String, ListObservation<SubscriptionInfo>>,
}

/// Keep the most recent successful list while the live tree requests a new
/// one. The current tree still reports its normal loading and error states.
#[derive(Debug)]
pub(crate) struct ListObservation<T> {
    #[cfg(not(target_arch = "wasm32"))]
    pending: Option<RequestId>,
    last_good: Option<Vec<T>>,
    observed_at: Option<OffsetDateTime>,
}

impl<T> Default for ListObservation<T> {
    fn default() -> Self {
        Self {
            #[cfg(not(target_arch = "wasm32"))]
            pending: None,
            last_good: None,
            observed_at: None,
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl<T> ListObservation<T> {
    pub(crate) fn begin(&mut self, current: &mut Loadable<Vec<T>>, request: RequestId) {
        if let Loadable::Loaded(rows) = std::mem::replace(current, Loadable::Loading) {
            self.last_good = Some(rows);
        }
        self.pending = Some(request);
    }

    pub(crate) fn is_pending(&self, request: RequestId) -> bool {
        self.pending == Some(request)
    }

    pub(crate) fn finish(
        &mut self,
        current: &mut Loadable<Vec<T>>,
        outcome: Loadable<Vec<T>>,
        at: OffsetDateTime,
    ) {
        self.pending = None;
        if matches!(outcome, Loadable::Loaded(_)) {
            self.last_good = None;
            self.observed_at = Some(at);
        }
        *current = outcome;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SampleStatus<'a> {
    NotLoaded,
    Updating,
    Loaded,
    Failed(&'a str),
}

#[derive(Debug)]
pub(crate) struct Sample<'a, T> {
    pub(crate) status: SampleStatus<'a>,
    pub(crate) rows: Option<&'a [T]>,
    pub(crate) observed_at: Option<OffsetDateTime>,
}

impl<'a, T> Sample<'a, T> {
    pub(crate) fn read(
        current: Option<&'a Loadable<Vec<T>>>,
        observation: Option<&'a ListObservation<T>>,
    ) -> Self {
        let observed_at = observation.and_then(|sample| sample.observed_at);
        let previous = observation.and_then(|sample| sample.last_good.as_deref());
        let (status, rows) = match current {
            None | Some(Loadable::NotLoaded) => (SampleStatus::NotLoaded, None),
            Some(Loadable::Loading) => (SampleStatus::Updating, previous),
            Some(Loadable::Loaded(rows)) => (SampleStatus::Loaded, Some(rows.as_slice())),
            Some(Loadable::Failed(error)) => (SampleStatus::Failed(error), previous),
        };
        Self {
            status,
            rows,
            observed_at: observed_at.filter(|_| rows.is_some()),
        }
    }

    pub(crate) fn is_stale(&self) -> bool {
        self.rows.is_some() && self.status != SampleStatus::Loaded
    }
}
