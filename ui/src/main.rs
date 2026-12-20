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

use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};

use eframe::egui;
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{TrayIcon, TrayIconBuilder};

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("MementoFS Graph")
            .with_inner_size([1100.0, 720.0]),
        ..Default::default()
    };

    eframe::run_native(
        "mementofs-ui",
        options,
        Box::new(|cc| Ok(Box::new(ViewerApp::new(cc)))),
    )
}

/// The viewer window and its tray icon.
struct ViewerApp {
    /// Kept alive for the lifetime of the app; dropping it removes the icon.
    _tray: Option<TrayIcon>,
    menu_events: Receiver<MenuEvent>,
    show_id: MenuId,
    quit_id: MenuId,
    should_quit: bool,
}

impl ViewerApp {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let ctx = cc.egui_ctx.clone();
        let (sender, menu_events) = channel();
        // The handler runs on the platform event-loop thread. Waking egui
        // here keeps the tray responsive while the window is hidden.
        MenuEvent::set_event_handler(Some(Arc::new(move |event| {
            let _ = sender.send(event);
            ctx.request_repaint();
        })));

        let menu = Menu::new();
        let show = MenuItem::new("Show graph", true, None);
        let quit = MenuItem::new("Quit", true, None);
        let _ = menu.append_items(&[&show, &PredefinedMenuItem::separator(), &quit]);

        // Created after the event loop starts (eframe calls us from it), which
        // is what the Windows and macOS backends require.
        let tray = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_icon(tray_icon())
            .with_tooltip("MementoFS graph viewer")
            .build()
            .ok();

        Self {
            _tray: tray,
            menu_events,
            show_id: show.id().clone(),
            quit_id: quit.id().clone(),
            should_quit: false,
        }
    }
}

impl eframe::App for ViewerApp {
    /// Runs even while the window is hidden, so tray events and close-to-tray
    /// keep working when only the tray icon is visible.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        while let Ok(event) = self.menu_events.try_recv() {
            if event.id == self.show_id {
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            } else if event.id == self.quit_id {
                self.should_quit = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }

        if ctx.input(|input| input.viewport().close_requested()) && !self.should_quit {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        egui::CentralPanel::default().show(ui, |ui| {
            ui.heading("MementoFS graph");
            ui.label("Experimental viewer: read-only, aggregates only, no touch.");
            ui.separator();
            ui.label("Graph canvas lands in the next milestone.");
        });
    }
}

/// A simple generated tray icon, so the crate needs no binary asset yet.
fn tray_icon() -> tray_icon::Icon {
    const SIZE: u32 = 32;
    let mut rgba = vec![0_u8; (SIZE * SIZE * 4) as usize];
    let center = (SIZE as f32 - 1.0) / 2.0;
    let radius = center - 2.0;
    for y in 0..SIZE {
        for x in 0..SIZE {
            let dx = x as f32 - center;
            let dy = y as f32 - center;
            if dx * dx + dy * dy <= radius * radius {
                let offset = ((y * SIZE + x) * 4) as usize;
                rgba[offset..offset + 4].copy_from_slice(&[0x4f, 0x8f, 0xd8, 0xff]);
            }
        }
    }
    tray_icon::Icon::from_rgba(rgba, SIZE, SIZE).expect("32x32 RGBA is a valid tray icon")
}
