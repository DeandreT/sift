//! Support output accepts only compile-time metadata and typed observations.

use std::collections::VecDeque;
use std::fmt::Write as _;

use sift_backend::{BackendError, Event};
use sift_core::{
    config::{AuthMethod, NamespaceProfile},
    connection::TransportType,
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

const MAX_ERRORS: usize = 24;

#[derive(Debug, Clone, Copy)]
pub(crate) enum ErrorCategory {
    Configuration,
    Connection,
    EntityRead,
    EntityChange,
    MessageRead,
    MessageSend,
    LockRenewal,
    Settlement,
    Session,
    Transfer,
    BulkOperation,
    ReplayUnconfirmed,
}

impl ErrorCategory {
    pub(crate) fn backend_failure(event: &Event) -> Option<(Self, &BackendError)> {
        Some(match event {
            Event::Connected {
                result: Err(error), ..
            } => (Self::Connection, error),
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
            } => (Self::EntityRead, error),
            Event::Mutated {
                result: Err(error), ..
            } => (Self::EntityChange, error),
            Event::Messages {
                result: Err(error), ..
            } => (Self::MessageRead, error),
            Event::Sent {
                result: Err(error), ..
            } => (Self::MessageSend, error),
            Event::ScheduledCancelled {
                result: Err(error), ..
            } => (Self::Settlement, error),
            Event::Session {
                result: Err(error), ..
            }
            | Event::SessionSettled {
                result: Err(error), ..
            } => (Self::Session, error),
            Event::NamespaceTransfer {
                result: Err(error), ..
            } => (Self::Transfer, error),
            Event::OpFinished {
                result: Err(error), ..
            }
            | Event::ReplayFinished {
                result: Err(error), ..
            } => (Self::BulkOperation, error),
            _ => return None,
        })
    }

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Configuration => "Configuration error",
            Self::Connection => "Connection failed",
            Self::EntityRead => "Entity read failed",
            Self::EntityChange => "Entity change failed",
            Self::MessageRead => "Message read failed",
            Self::MessageSend => "Message send failed",
            Self::LockRenewal => "Lock renewal failed",
            Self::Settlement => "Settlement or cancellation failed",
            Self::Session => "Session operation failed",
            Self::Transfer => "Namespace transfer failed",
            Self::BulkOperation => "Bulk message operation failed",
            Self::ReplayUnconfirmed => "Replay confirmation missing",
        }
    }

    pub(crate) const fn guidance(self) -> &'static str {
        match self {
            Self::Configuration => {
                "Check access to the configuration file and the original error in the log."
            }
            Self::Connection => {
                "Check network reachability, transport, and whether the credentials or sign-in are current."
            }
            Self::EntityRead => {
                "Check the entity still exists and the connection can read its metadata."
            }
            Self::EntityChange => {
                "Refresh the entity and check management permissions before retrying the change."
            }
            Self::MessageRead => {
                "Check receive permissions and confirm the message source is still available."
            }
            Self::MessageSend => {
                "Delivery was not confirmed. Check the destination before resending."
            }
            Self::LockRenewal => {
                "Refresh the message view and check which deliveries still hold their locks."
            }
            Self::Settlement => {
                "Refresh the message view and check that the lock or scheduled delivery is still valid."
            }
            Self::Session => {
                "Verify the active session lock and refresh the session before retrying."
            }
            Self::Transfer => {
                "Check local file access and management permissions. Inspect the destination before retrying."
            }
            Self::BulkOperation => {
                "Check both the source and destination before retrying; the operation may have partly completed."
            }
            Self::ReplayUnconfirmed => {
                "Check the replay report and verify the source and destination before retrying."
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ConnectionMode {
    transport: TransportType,
    auth: AuthMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AuthMode {
    Sas,
    EntraId,
}

#[derive(Debug, Default)]
pub(crate) struct Diagnostics {
    modes: Vec<ConnectionMode>,
    errors: VecDeque<(OffsetDateTime, ErrorCategory)>,
}

impl Diagnostics {
    pub(crate) fn observe_mode(&mut self, profile: &NamespaceProfile) {
        let mode = ConnectionMode {
            transport: profile.transport,
            auth: match profile.auth {
                AuthMethod::ConnectionString => AuthMode::Sas,
                AuthMethod::AzureAd { .. } | AuthMethod::ServicePrincipal { .. } => {
                    AuthMode::EntraId
                }
            },
        };
        if !self.modes.contains(&mode) {
            self.modes.push(mode);
        }
    }

    pub(crate) fn record(&mut self, time: OffsetDateTime, category: ErrorCategory) {
        if self.errors.len() == MAX_ERRORS {
            self.errors.pop_front();
        }
        self.errors.push_back((time, category));
    }

    pub(crate) fn clear_errors(&mut self) {
        self.errors.clear();
    }

    pub(crate) fn report(&self) -> String {
        // The bound is structural: at most four mode combinations and 24
        // errors, each rendered only from a fixed label and UTC timestamp.
        let mut text = format!(
            "Sift version: {}\nPlatform: {} ({})\nTransport / authentication attempted this run:\n",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS,
            std::env::consts::ARCH,
        );
        if self.modes.is_empty() {
            text.push_str("  None observed\n");
        }
        for mode in &self.modes {
            let transport = match mode.transport {
                TransportType::AmqpTcp => "AMQP TCP",
                TransportType::AmqpWebSockets => "AMQP WebSockets",
            };
            let auth = match mode.auth {
                AuthMode::Sas => "SAS",
                AuthMode::EntraId => "Microsoft Entra ID",
            };
            let _ = writeln!(text, "  {transport} / {auth}");
        }
        text.push_str("Recent error categories (UTC):\n");
        if self.errors.is_empty() {
            text.push_str("  None recorded\n");
        }
        for &(time, category) in self.errors.iter().rev() {
            if let Ok(timestamp) = time.format(&Rfc3339) {
                let _ = writeln!(text, "  {timestamp}  {}", category.label());
            }
        }
        text
    }
}
