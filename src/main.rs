#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod audio;
mod library;
mod lyrics;
mod persist;
mod sources;
mod youtube;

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
            install_cjk_font_fallback(&cc.egui_ctx);
            Ok(Box::new(app::PlayerApp::new()))
        }),
    )
}

/// Load a Windows CJK system font as a fallback so Chinese/Japanese/Korean
/// song titles, artists, and lyrics render properly instead of `□` boxes.
/// The font is read from disk at startup (not bundled), so the .exe stays
/// small; English text keeps egui's crisp default font, with CJK glyphs
/// falling back cleanly.
fn install_cjk_font_fallback(ctx: &egui::Context) {
    // Checked in order of typographic quality for Chinese UI text.
    const CANDIDATES: [&str; 5] = [
        r"C:\Windows\Fonts\msyh.ttc",     // Microsoft YaHei
        r"C:\Windows\Fonts\msyh.ttf",
        r"C:\Windows\Fonts\simsun.ttc",   // SimSun
        r"C:\Windows\Fonts\simhei.ttf",   // SimHei
        r"C:\Windows\Fonts\msgothic.ttc", // MS Gothic (Japanese fallback)
    ];
    let Some(path) = CANDIDATES
        .iter()
        .find(|p| std::path::Path::new(p).is_file())
    else {
        eprintln!("fonts: no Windows CJK font found; CJK text may show boxes");
        return;
    };
    let Ok(bytes) = std::fs::read(path) else {
        eprintln!("fonts: cannot read {path}");
        return;
    };

    let mut fonts = egui::FontDefinitions::default();
    // .ttc files are font collections: index 0 picks the first face.
    // .ttc files are font collections; egui reads face index 0 by default.
    fonts.font_data.insert(
        "cjk_fallback".to_owned(),
        std::sync::Arc::new(egui::FontData::from_owned(bytes)),
    );
    // Append (not prepend) so English keeps the default font and CJK
    // characters fall back cleanly.
    for family in [
        egui::FontFamily::Proportional,
        egui::FontFamily::Monospace,
    ] {
        fonts
            .families
            .entry(family)
            .or_default()
            .push("cjk_fallback".to_owned());
    }
    ctx.set_fonts(fonts);
    eprintln!("fonts: CJK fallback loaded from {path}");
}
