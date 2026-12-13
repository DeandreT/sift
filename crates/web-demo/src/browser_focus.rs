//! Same-origin focus handoff between the Pages launcher and the demo canvas.

use eframe::wasm_bindgen::{JsCast as _, closure::Closure};

fn pause_focus_id() -> egui::Id {
    egui::Id::new("sift-demo-focus-pause")
}

pub(crate) fn install(canvas: &web_sys::HtmlCanvasElement, ctx: &egui::Context) {
    let ctx = ctx.clone();
    let enter = Closure::<dyn FnMut(web_sys::Event)>::new(move |_| {
        ctx.data_mut(|data| data.insert_temp(pause_focus_id(), true));
        ctx.request_repaint();
    });
    if canvas
        .add_event_listener_with_callback("sift-enter-demo", enter.as_ref().unchecked_ref())
        .is_ok()
    {
        // The canvas and its single web runner live for the document.
        enter.forget();
    }
}

pub(crate) fn take_pause_focus_request(ctx: &egui::Context) -> bool {
    ctx.data_mut(|data| data.remove_temp::<bool>(pause_focus_id()))
        .unwrap_or_default()
}

pub(crate) fn set_simulation_paused(paused: bool) {
    if let Some(canvas) = web_sys::window()
        .and_then(|window| window.document())
        .and_then(|document| document.get_element_by_id("sift_canvas"))
    {
        let state = if paused { "paused" } else { "running" };
        let _ = canvas.set_attribute(
            "aria-label",
            &format!("Sift workspace. Press Control or Command K for commands. Simulation {state}"),
        );
    }
}

pub(crate) fn take_leave_request(ctx: &egui::Context) -> bool {
    let Some(window) = web_sys::window() else {
        return false;
    };
    if !window
        .frame_element()
        .is_ok_and(|element| element.is_some())
    {
        return false;
    }
    ctx.input_mut(|input| {
        input.events.iter().any(|event| {
            matches!(
                event,
                egui::Event::Key {
                    key: egui::Key::Escape,
                    pressed: true,
                    repeat: false,
                    modifiers,
                    ..
                } if modifiers.is_none()
            )
        }) && input.consume_key(egui::Modifiers::NONE, egui::Key::Escape)
    })
}

pub(crate) fn leave_demo() {
    if let Some(document) = web_sys::window().and_then(|window| window.document())
        && let Ok(event) = web_sys::Event::new("sift-leave-demo")
    {
        let _ = document.dispatch_event(&event);
    }
}
