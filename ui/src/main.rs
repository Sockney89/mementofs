//! Tray-launched, read-only graph viewer for MementoFS.
//!
//! The viewer is a thin client by design:
//!
//! - it never loads the graph into memory; every query is an aggregate or a
//!   paged projection served by the daemon,
//! - all note reads go through the non-touching `peek` path, so human
//!   browsing never changes access counts or TTLs -- touching is an agent
//!   signal, not a UI one,
//! - closing the window hides it to the system tray instead of exiting.

// No console window for the release build; debug keeps it for logs.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app;
mod cache;
mod canvas;
mod client;
mod graph;
mod history;
mod layout;

fn main() -> eframe::Result<()> {
    let data_dir = app::resolve_data_dir();
    let Some(instance) = app::acquire_instance_lock(&data_dir) else {
        eprintln!(
            "mementofs-ui: another viewer is already running for {}",
            data_dir.display()
        );
        return Ok(());
    };

    // Start hidden when launched from autostart; the tray icon brings it back.
    let start_hidden = std::env::args_os().any(|arg| arg.to_str() == Some("--minimized"));
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("MementoFS Graph")
            .with_inner_size([1100.0, 720.0])
            .with_icon(app::window_icon())
            .with_visible(!start_hidden),
        ..Default::default()
    };

    eframe::run_native(
        "mementofs-ui",
        options,
        Box::new(move |cc| Ok(Box::new(app::ViewerApp::new(cc, data_dir, instance)))),
    )
}
