//! sift — a cross-platform Azure Service Bus explorer.

// Hide the console window on Windows release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod menu_key;

fn main() -> eframe::Result {
    let log = sift_ui::logging::init();

    // Headless import: `sift --import-legacy <path>` migrates namespace
    // profiles from a legacy XML config into the config + OS secret store.
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(pos) = args.iter().position(|a| a == "--import-legacy") {
        import_legacy_and_exit(args.get(pos + 1).map(std::path::PathBuf::from));
        return Ok(());
    }

    tracing::info!("sift {} starting", env!("CARGO_PKG_VERSION"));

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("sift")
            .with_inner_size([1280.0, 800.0])
            .with_min_inner_size([900.0, 600.0]),
        ..Default::default()
    };
    let events = winit::event_loop::EventLoop::with_user_event().build()?;
    let app = eframe::create_native(
        "sift",
        options,
        Box::new(move |cc| Ok(Box::new(sift_ui::app::SiftApp::new(cc, log)))),
        &events,
    );
    events.run_app(&mut menu_key::MenuKey(app))?;
    Ok(())
}

fn import_legacy_and_exit(path: Option<std::path::PathBuf>) {
    let Some(path) = path else {
        tracing::error!("usage: sift --import-legacy <path-to-config>");
        std::process::exit(1);
    };

    let secrets = sift_core::secrets::open_default_store();
    if !secrets.status().is_persistent() {
        tracing::error!("Legacy import requires persistent credential storage.");
        std::process::exit(1);
    }
    let journal = sift_core::secrets::CredentialJournal::new(secrets.as_ref());
    let result = journal
        .update(|config, store| sift_core::legacy_import::import_from_file(&path, config, store));
    match result {
        Ok((_, report)) => {
            for warning in &report.warnings {
                tracing::warn!("{warning}");
            }
            for (name, reason) in &report.skipped {
                tracing::warn!("skipped '{name}': {reason}");
            }
            tracing::info!(
                "imported from {}: {report} (secrets stored in {})",
                path.display(),
                secrets.backend_name()
            );
        }
        Err(e) => {
            tracing::error!("import failed: {e}");
            std::process::exit(1);
        }
    }
}
