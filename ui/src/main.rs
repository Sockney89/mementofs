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

mod app;
mod cache;
mod canvas;
mod client;
mod graph;
mod layout;

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("MementoFS Graph")
            .with_inner_size([1100.0, 720.0]),
        ..Default::default()
    };

    eframe::run_native(
        "mementofs-ui",
        options,
        Box::new(|cc| Ok(Box::new(app::ViewerApp::new(cc)))),
    )
}
