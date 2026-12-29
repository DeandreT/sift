//! The async half of sift: a tokio runtime on a dedicated thread, driven by
//! [`bridge::Command`] messages from the UI and answering with
//! [`bridge::Event`] messages.
//!
//! The contract with the GUI: the UI thread never blocks, and this crate
//! never touches UI state. All communication crosses one pair of channels.

#[cfg(all(not(target_arch = "wasm32"), not(panic = "unwind")))]
compile_error!("The native Sift backend requires panic unwinding to contain failed operations.");

#[cfg(not(target_arch = "wasm32"))]
pub mod archive;
#[cfg(not(target_arch = "wasm32"))]
pub mod backend;
pub mod bridge;
#[cfg(not(target_arch = "wasm32"))]
pub mod bulk;
pub mod correction;
pub mod demo;
#[cfg(not(target_arch = "wasm32"))]
pub mod investigation;
#[cfg(not(target_arch = "wasm32"))]
mod peek_inspection;
mod replay_route;
#[cfg(not(target_arch = "wasm32"))]
mod rule_edit;
#[cfg(not(target_arch = "wasm32"))]
mod sb_runtime;
mod stateless_write;

#[cfg(not(target_arch = "wasm32"))]
pub use backend::{RepaintFn, spawn, spawn_lock_owner, spawn_with_retry};
#[cfg(not(target_arch = "wasm32"))]
pub use bridge::BackendHandle;
#[cfg(not(target_arch = "wasm32"))]
pub use bridge::ReviewedNamespaceFile;
pub use bridge::{
    BackendError, BatchProgress, BatchSendReport, Command, Disposition, EntityDescription,
    EntityInfo, EntityPath, Event, HeldDelivery, LockAction, LockEntry, LockOutcome, LockReport,
    MessageSource, MessageSubQueue, MutationOp, NamespaceId, OpId, OpKind, OpSummary, ReceiveMode,
    ReplayEffects, ReplayEntry, ReplayOutcome, ReplayPublishEffect, ReplayReport, ReplaySelection,
    ReplaySourceEffect, RequestId, SessionSettlement, SessionSnapshot, SessionState,
    SessionStateChange, SessionStateError, SessionStateTarget,
};
#[cfg(not(target_arch = "wasm32"))]
pub use peek_inspection::{InspectedBody, InspectedMessage, InspectionError, InspectionPage};
pub use replay_route::{
    ReplayMode, ReplayPatch, ReplayPlan, ReplayProgress, ReplayScope, ReplayTarget, RouteConnection,
};
#[cfg(not(target_arch = "wasm32"))]
pub use sb_runtime::validate_publish_message;
pub use sift_mgmt::NamespaceExport;
pub use stateless_write::{StatelessReceipt, StatelessWrite, WritePhase};
