//! Lumen: a small, memory-conscious browser.
//! Chrome = egui (eframe: winit + wgpu). Pages = wry child webviews.
//!
//! Linux build deps: libwebkit2gtk-4.1-dev libgtk-3-dev (X11 session required).

mod app;
mod bookmarks;
mod downloads;
mod groups;
mod history;
mod tabs;
mod ui;

use eframe::egui;

fn main() -> eframe::Result<()> {
    // wry child webviews can only be embedded in X11 windows on Linux.
    #[cfg(target_os = "linux")]
    {
        std::env::remove_var("WAYLAND_DISPLAY");
        std::env::set_var("GDK_BACKEND", "x11");
        gtk::init().expect("failed to initialise GTK (needed by WebKitGTK)");
    }

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1280.0, 800.0])
            .with_min_inner_size([640.0, 400.0])
            .with_title("Lumen"),
        renderer: eframe::Renderer::Wgpu,
        ..Default::default()
    };

    eframe::run_native(
        "Lumen",
        options,
        Box::new(|cc| Ok(Box::new(app::BrowserApp::new(cc)))),
    )
}
