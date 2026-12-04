#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod audio;
mod library;
mod lyrics;
mod persist;
mod sources;

use eframe::egui;

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1100.0, 720.0])
            .with_min_inner_size([820.0, 560.0]),
        ..Default::default()
    };

    eframe::run_native(
        "rustify-player",
        options,
        Box::new(|cc| {
            app::PlayerApp::configure_style(&cc.egui_ctx);
            Ok(Box::new(app::PlayerApp::new()))
        }),
    )
}
