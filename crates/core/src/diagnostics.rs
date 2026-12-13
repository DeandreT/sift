//! Bounded support reports shared by the desktop and CLI.

use std::collections::VecDeque;
use std::fmt::Write as _;

use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use crate::config::{AuthMethod, NamespaceProfile};
use crate::connection::TransportType;

const MAX_ERRORS: usize = 24;

#[derive(Debug, Clone, Copy)]
pub enum ErrorCategory {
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
    #[must_use]
    pub const fn label(self) -> &'static str {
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
pub struct Diagnostics {
    modes: Vec<ConnectionMode>,
    errors: VecDeque<(OffsetDateTime, ErrorCategory)>,
}

impl Diagnostics {
    pub fn observe_mode(&mut self, profile: &NamespaceProfile) {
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

    pub fn record(&mut self, time: OffsetDateTime, category: ErrorCategory) {
        if self.errors.len() == MAX_ERRORS {
            self.errors.pop_front();
        }
        self.errors.push_back((time, category));
    }

    pub fn clear_errors(&mut self) {
        self.errors.clear();
    }

    #[must_use]
    pub fn report(&self) -> String {
        // At most four mode combinations and 24 errors, typed and rendered
        // exclusively from fixed labels, UTC timestamps and build metadata.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_keeps_the_four_mode_pairs_and_latest_24_error_categories() {
        let mut diagnostics = Diagnostics::default();
        let mut profile = NamespaceProfile::new_connection_string("sentinel_profile".to_owned());
        for auth in [
            AuthMethod::ConnectionString,
            AuthMethod::AzureAd {
                tenant_id: Some("sentinel_tenant".to_owned()),
            },
            AuthMethod::ServicePrincipal {
                tenant_id: uuid::Uuid::nil(),
                client_id: uuid::Uuid::max(),
            },
        ] {
            profile.auth = auth;
            for transport in [TransportType::AmqpTcp, TransportType::AmqpWebSockets] {
                profile.transport = transport;
                diagnostics.observe_mode(&profile);
                diagnostics.observe_mode(&profile);
            }
        }
        let start = OffsetDateTime::UNIX_EPOCH;
        diagnostics.record(start, ErrorCategory::Configuration);
        for second in 1..=30 {
            diagnostics.record(
                start + time::Duration::seconds(second),
                ErrorCategory::MessageSend,
            );
        }

        let report = diagnostics.report();
        let (modes, errors) = report
            .split_once("Recent error categories (UTC):\n")
            .expect("report sections");
        assert_eq!(
            modes.lines().skip(3).collect::<Vec<_>>(),
            [
                "  AMQP TCP / SAS",
                "  AMQP WebSockets / SAS",
                "  AMQP TCP / Microsoft Entra ID",
                "  AMQP WebSockets / Microsoft Entra ID",
            ]
        );
        assert_eq!(errors.lines().count(), 24);
        assert!(errors.starts_with("  1970-01-01T00:00:30Z  Message send failed\n"));
        assert!(errors.ends_with("  1970-01-01T00:00:07Z  Message send failed\n"));
        assert!(!report.contains("sentinel"));
        assert!(report.len() <= 2048);
    }
}
