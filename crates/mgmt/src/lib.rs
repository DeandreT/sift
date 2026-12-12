//! Client for the Azure Service Bus ATOM-XML management REST API — the same
//! namespace-level API that .NET's `ServiceBusAdministrationClient` wraps.
//! Rust has no official equivalent, so sift implements it in-house.
//!
//! Supports SAS and Entra authentication, entity CRUD, and namespace transfer.

#[cfg(not(target_arch = "wasm32"))]
pub mod auth;

#[cfg(not(target_arch = "wasm32"))]
mod atom;
#[cfg(not(target_arch = "wasm32"))]
pub mod client;
pub mod error;
pub mod model;
pub mod rule_preview;
pub mod transfer;
#[cfg(not(target_arch = "wasm32"))]
mod write;

#[cfg(not(target_arch = "wasm32"))]
pub use client::{Authorizer, EntityRevision, ManagementClient, SharedRetryConfig};
pub use error::MgmtError;
pub use model::{
    CorrelationPropertyType, EntityRuntimeInfo, EntityStatus, MessageCountDetails, NamespaceInfo,
    QueueInfo, QueueProperties, RuleFilter, RuleInfo, RuleProperties, SubscriptionInfo,
    SubscriptionProperties, TopicInfo, TopicProperties, format_iso8601, is_unlimited,
    parse_iso8601, unlimited,
};
pub use transfer::{ImportOutcome, ImportPolicy, NamespaceExport};
