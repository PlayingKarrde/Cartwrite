//! The Cartwrite desktop app. `main.rs` runs it on Windows, Linux and macOS; the `cartwrite-android` crate runs it
//! on Android.

mod app;
mod dialog;
mod icon;
mod theme;
mod worker;

pub use cartwrite_core;
pub use eframe;

/// Window options for the desktop platforms.
pub fn desktop_options() -> eframe::NativeOptions {
    eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("Cartwrite")
            .with_inner_size([1040.0, 740.0])
            .with_min_inner_size([860.0, 560.0])
            .with_icon(eframe::egui::IconData { rgba: icon::render(256, icon::ICON_RED), width: 256, height: 256 })
            .with_drag_and_drop(true),
        ..Default::default()
    }
}

/// Runs the app until its window closes.
pub fn run(options: eframe::NativeOptions) -> eframe::Result<()> {
    eframe::run_native("Cartwrite", options, Box::new(|cc| Ok(Box::new(app::App::new(cc)))))
}
