pub mod connect_dialog;
pub mod dashboard;
pub mod dialogs;
pub mod edit_dialog;
pub mod entity_view;
mod environment_badge;
#[cfg(not(target_arch = "wasm32"))]
pub mod log_panel;
mod message_table;
pub mod messages_view;
pub(crate) mod payload_text;
pub mod replay;
pub mod send_dialog;
pub mod sessions_view;
pub mod tabs;
pub mod tree_panel;
