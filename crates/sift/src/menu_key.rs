//! egui has no Menu key. Translate it before egui-winit drops it, leaving
//! focus, shortcut handling and all other events to the regular eframe app.
use eframe::{EframeWinitApplication, UserEvent};
use winit::{
    application::ApplicationHandler,
    event::{DeviceEvent, DeviceId, StartCause, WindowEvent},
    event_loop::ActiveEventLoop,
    keyboard::{Key, NamedKey},
    window::WindowId,
};

pub(super) struct MenuKey<'a>(pub EframeWinitApplication<'a>);

impl ApplicationHandler<UserEvent> for MenuKey<'_> {
    fn window_event(&mut self, events: &ActiveEventLoop, window: WindowId, mut event: WindowEvent) {
        if let WindowEvent::KeyboardInput { event: key, .. } = &mut event
            && key.logical_key == Key::Named(NamedKey::ContextMenu)
        {
            key.logical_key = Key::Named(NamedKey::F10);
        }
        self.0.window_event(events, window, event);
    }

    fn new_events(&mut self, events: &ActiveEventLoop, cause: StartCause) {
        self.0.new_events(events, cause);
    }
    fn resumed(&mut self, events: &ActiveEventLoop) {
        self.0.resumed(events);
    }
    fn user_event(&mut self, events: &ActiveEventLoop, event: UserEvent) {
        self.0.user_event(events, event);
    }
    fn device_event(&mut self, events: &ActiveEventLoop, id: DeviceId, event: DeviceEvent) {
        self.0.device_event(events, id, event);
    }
    fn about_to_wait(&mut self, events: &ActiveEventLoop) {
        self.0.about_to_wait(events);
    }
    fn suspended(&mut self, events: &ActiveEventLoop) {
        self.0.suspended(events);
    }
    fn exiting(&mut self, events: &ActiveEventLoop) {
        self.0.exiting(events);
    }
    fn memory_warning(&mut self, events: &ActiveEventLoop) {
        self.0.memory_warning(events);
    }
}
