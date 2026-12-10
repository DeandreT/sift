use sift_core::config::AppConfig;
use sift_ui::state::{AppAction, EntityPage, ScopedEntity};
use sift_ui::ui::{
    appearance::Appearance,
    command_palette::{self, OpenTabTarget, PaletteCommand, PaletteContext, PaletteSurface},
    tabs::TabId,
};

use super::{DEMO_NAMESPACE, DemoApp};

impl DemoApp {
    pub(super) fn has_blocking_modal(&self) -> bool {
        self.confirm.is_some()
            || self.replay_report.is_some()
            || self.edit_dialog.is_some()
            || self.appearance.is_some()
            || (self.composer.dialog_namespace().is_some() && !self.composer.is_parked())
    }

    pub(super) fn handle_palette_shortcut(&mut self, ctx: &egui::Context) {
        if !self.has_blocking_modal() && command_palette::consume_shortcut(ctx) {
            if self.palette.is_open() {
                self.palette.dismiss(ctx);
            } else {
                self.palette.open_from(ctx);
            }
        }
    }

    pub(super) fn show_palette(&mut self, ctx: &egui::Context, config: &AppConfig) {
        let active_tab = self
            .dock
            .find_active_focused()
            .map(|(_, tab)| tab.clone())
            .or_else(|| {
                self.dock
                    .iter_leaves()
                    .find_map(|(_, leaf)| leaf.tabs.get(leaf.active.0).cloned())
            });
        self.palette
            .sync_active_tab(active_tab.as_ref(), &self.entities);
        if !self.palette.is_open() {
            return;
        }
        if self.has_blocking_modal() {
            self.palette.close();
            return;
        }

        let active_entity = match &active_tab {
            Some(TabId::Entity(scoped)) => Some(scoped.clone()),
            _ => None,
        };
        let context = PaletteContext {
            config,
            connections: &self.connections,
            dock: &self.dock,
            popped_out: &[],
            open_entities: &self.entities,
            active_tab,
            active_entity,
        };
        if let Some(command) =
            command_palette::show(ctx, &mut self.palette, &context, PaletteSurface::Demo)
        {
            self.run_palette_command(command);
            ctx.request_repaint();
        }
    }

    fn run_palette_command(&mut self, command: PaletteCommand) {
        match command {
            PaletteCommand::FocusTab(OpenTabTarget::Docked(tab)) => {
                if let Some(location) = self.dock.find_tab(&tab) {
                    let _ = self.dock.set_active_tab(location);
                    self.dock.set_focused_node_and_surface(location.node_path());
                }
            }
            PaletteCommand::OpenEntity { scoped, page } => {
                self.run_action(match page {
                    Some(page) => AppAction::OpenEntityPage { scoped, page },
                    None => AppAction::OpenEntity(scoped),
                });
            }
            PaletteCommand::OpenDashboard => self.run_action(AppAction::OpenDashboard),
            PaletteCommand::PeekMessages { ns, source } => {
                let scoped = ScopedEntity::new(ns, source.entity.clone());
                let page = if source.dead_letter {
                    EntityPage::DeadLetter
                } else {
                    EntityPage::Messages
                };
                self.run_action(AppAction::OpenEntityPage { scoped, page });
                let count = self.message_view_mut(&source).fetch_count;
                self.run_action(AppAction::PeekMessages {
                    ns,
                    from_seq: None,
                    count,
                    source,
                });
            }
            PaletteCommand::ComposeMessage { ns, target } => {
                self.run_action(AppAction::OpenSendDialog {
                    ns,
                    target,
                    prefill: None,
                });
            }
            PaletteCommand::RefreshEntities { .. } => {
                self.run_action(AppAction::RefreshTree(DEMO_NAMESPACE));
            }
            PaletteCommand::OpenSettings => {
                self.appearance = Some(Appearance::new(self.ui_config.clone()));
            }
            PaletteCommand::SetTheme(preference) => {
                let mut preview = Appearance::new(self.ui_config.clone());
                preview.set_preference(preference);
                self.appearance = Some(preview);
            }
            PaletteCommand::SetThemePreset { mode, id } => {
                let mut preview = Appearance::new(self.ui_config.clone());
                preview.preview_preset(mode, id);
                self.appearance = Some(preview);
            }
            PaletteCommand::FocusTab(OpenTabTarget::PoppedOut(_))
            | PaletteCommand::OpenConnectDialog
            | PaletteCommand::ApplySavedTriageView { .. } => {}
        }
    }
}
