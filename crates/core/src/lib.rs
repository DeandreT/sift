//! Core domain logic for sift: connection-string parsing, SAS token generation,
//! application configuration, and secret storage.
//!
//! This crate is deliberately free of async runtimes, Azure SDKs, and GUI
//! dependencies so that every piece of it is unit-testable in isolation.

pub mod body;
pub mod body_compare;
pub mod config;
pub mod connection;
pub mod diagnostics;
pub mod legacy_import;
pub mod message;
pub mod message_batch;
pub mod message_file;
pub mod payload_layers;
pub mod payload_pages;
pub mod sas;
pub mod secrets;
pub mod send_preset;
pub mod theme;
pub mod triage;
pub mod write_confirmation;

pub use config::{AppConfig, AuthMethod, NamespaceProfile};
pub use connection::{Credential, NamespaceConnection, TransportType};
pub use sas::{SasToken, SasTokenProvider};
pub use secrets::{SecretKind, SecretRef, SecretStore, SecretStoreStatus, SecretString};
pub use theme::{CustomTheme, ResolvedTheme, Rgb, ThemeMode, ThemePalette};
