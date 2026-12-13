//! Desktop observations and local guidance for the shared support report.

use sift_backend::{BackendError, Event};
pub(crate) use sift_core::diagnostics::{Diagnostics, ErrorCategory};

pub(crate) fn backend_failure(event: &Event) -> Option<(ErrorCategory, &BackendError)> {
    use ErrorCategory as Category;

    Some(match event {
        Event::Connected {
            result: Err(error), ..
        } => (Category::Connection, error),
        Event::Queues {
            result: Err(error), ..
        }
        | Event::Topics {
            result: Err(error), ..
        }
        | Event::Subscriptions {
            result: Err(error), ..
        }
        | Event::Rules {
            result: Err(error), ..
        }
        | Event::Entity {
            result: Err(error), ..
        } => (Category::EntityRead, error),
        Event::Mutated {
            result: Err(error), ..
        } => (Category::EntityChange, error),
        Event::Messages {
            result: Err(error), ..
        } => (Category::MessageRead, error),
        Event::Sent {
            result: Err(error), ..
        } => (Category::MessageSend, error),
        Event::ScheduledCancelled {
            result: Err(error), ..
        } => (Category::Settlement, error),
        Event::Session {
            result: Err(error), ..
        }
        | Event::SessionSettled {
            result: Err(error), ..
        } => (Category::Session, error),
        Event::NamespaceTransfer {
            result: Err(error), ..
        } => (Category::Transfer, error),
        Event::OpFinished {
            result: Err(error), ..
        }
        | Event::ReplayFinished {
            result: Err(error), ..
        } => (Category::BulkOperation, error),
        _ => return None,
    })
}

pub(crate) const fn guidance(category: ErrorCategory) -> &'static str {
    match category {
        ErrorCategory::Configuration => {
            "Check access to the configuration file and the original error in the log."
        }
        ErrorCategory::Connection => {
            "Check network reachability, transport, and whether the credentials or sign-in are current."
        }
        ErrorCategory::EntityRead => {
            "Check the entity still exists and the connection can read its metadata."
        }
        ErrorCategory::EntityChange => {
            "Refresh the entity and check management permissions before retrying the change."
        }
        ErrorCategory::MessageRead => {
            "Check receive permissions and confirm the message source is still available."
        }
        ErrorCategory::MessageSend => {
            "Delivery was not confirmed. Check the destination before resending."
        }
        ErrorCategory::LockRenewal => {
            "Refresh the message view and check which deliveries still hold their locks."
        }
        ErrorCategory::Settlement => {
            "Refresh the message view and check that the lock or scheduled delivery is still valid."
        }
        ErrorCategory::Session => {
            "Verify the active session lock and refresh the session before retrying."
        }
        ErrorCategory::Transfer => {
            "Check local file access and management permissions. Inspect the destination before retrying."
        }
        ErrorCategory::BulkOperation => {
            "Check both the source and destination before retrying; the operation may have partly completed."
        }
        ErrorCategory::ReplayUnconfirmed => {
            "Check the replay report and verify the source and destination before retrying."
        }
    }
}
