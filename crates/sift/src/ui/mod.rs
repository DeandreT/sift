pub mod appearance;
pub mod command_palette;
pub mod connect_dialog;
pub mod dashboard;
pub mod dialogs;
pub mod edit_dialog;
pub mod entity_view;
mod environment_badge;
pub mod freshness;
mod json_tree;
#[cfg(not(target_arch = "wasm32"))]
pub mod log_panel;
pub(crate) mod message_table;
pub mod messages_view;
mod payload_diff;
mod payload_find;
pub(crate) mod payload_inspector;
pub(crate) mod payload_text;
pub mod replay;
pub mod send_dialog;
pub(crate) mod session_state;
pub mod sessions_view;
pub mod settings_dialog;
pub mod syntax;
pub mod tabs;
pub mod theme;
pub mod tree_panel;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod triage_views;
