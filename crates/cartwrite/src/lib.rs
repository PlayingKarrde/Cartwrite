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
    // `CARTWRITE_DEBUG_SIZE=832x468` opens the window at that size, smaller than it can normally be made, to check
    // the layout for a handheld's screen (that one is the AYN Thor's, in points).
    let debug_size = std::env::var("CARTWRITE_DEBUG_SIZE").ok().and_then(|s| {
        let (w, h) = s.split_once('x')?;
        Some([w.trim().parse::<f32>().ok()?, h.trim().parse::<f32>().ok()?])
    });
    eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("Cartwrite")
            .with_inner_size(debug_size.unwrap_or([1040.0, 740.0]))
            .with_min_inner_size(debug_size.unwrap_or([860.0, 560.0]))
            .with_icon(eframe::egui::IconData { rgba: icon::render(256, icon::ICON_RED), width: 256, height: 256 })
            .with_drag_and_drop(true),
        // eframe restores the saved window size over the one asked for, so debug runs keep their settings apart.
        persistence_path: debug_size.map(|[w, h]| std::env::temp_dir().join(format!("cartwrite-debug-{w}x{h}.ron"))),
        ..Default::default()
    }
}

/// Runs the app until its window closes.
pub fn run(options: eframe::NativeOptions) -> eframe::Result<()> {
    eframe::run_native("Cartwrite", options, Box::new(|cc| Ok(Box::new(app::App::new(cc)))))
}
