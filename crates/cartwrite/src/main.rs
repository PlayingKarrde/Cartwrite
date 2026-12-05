#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() -> cartwrite::eframe::Result<()> {
    cartwrite::run(cartwrite::desktop_options())
}
