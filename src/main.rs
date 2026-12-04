#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod audio;
mod library;
mod lyrics;
mod persist;
mod sources;
mod youtube;

use eframe::egui;
use egui::{Color32, Pos2, Rect, Shape};

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1100.0, 720.0])
            .with_min_inner_size([820.0, 560.0])
            .with_title("Sonora")
            .with_icon(sonora_window_icon()),
        ..Default::default()
    };

    eframe::run_native(
        "rustify-player",
        options,
        Box::new(|cc| {
            install_segoe_ui_primary(&cc.egui_ctx);
            app::PlayerApp::configure_style(&cc.egui_ctx);
            install_cjk_font_fallback(&cc.egui_ctx);
            Ok(Box::new(app::PlayerApp::new()))
        }),
    )
}

/// Draw the Sonora logo into a painter at `rect`: a 28x28 emerald rounded
/// square with an inner highlight, 3 white rounded equalizer bars in an
/// ascending-descending S-wave (10/16/12 px), and a tiny glowing accent dot
/// at the top-right corner. Reused by both the sidebar header and the
/// window-icon generator.
pub fn paint_sonora_logo(painter: &egui::Painter, rect: egui::Rect) {
    // Rounded square: emerald gradient (darker bottom-right) with a soft
    // inner highlight at the top-left.
    painter.add(Shape::rect_filled(
        rect,
        egui::CornerRadius::same(7),
        Color32::from_rgb(0x14, 0x8A, 0x3E),
    ));
    painter.add(Shape::rect_filled(
        Rect::from_min_size(rect.left_top(), egui::vec2(rect.width(), rect.height() / 2.0)),
        egui::CornerRadius {
            nw: 7,
            ne: 7,
            sw: 0,
            se: 0,
        },
        Color32::from_rgb(0x1D, 0xB9, 0x54),
    ));
    // 3 white rounded equalizer bars: ascending-descending S-wave.
    let bar_w = 3.5;
    let heights = [10.0, 16.0, 12.0];
    let spacing = 6.0;
    let total_w = bar_w * 3.0 + spacing * 2.0;
    let start_x = rect.center().x - total_w / 2.0 + bar_w / 2.0;
    for (i, h) in heights.iter().enumerate() {
        let x = start_x + i as f32 * (bar_w + spacing);
        let bar = Rect::from_center_size(
            Pos2::new(x, rect.center().y),
            egui::vec2(bar_w, *h),
        );
        painter.add(Shape::rect_filled(
            bar,
            egui::CornerRadius::same(2),
            Color32::WHITE,
        ));
    }
    // Tiny glowing accent dot at the top-right corner.
    let dot_center = Pos2::new(rect.right() - 5.0, rect.top() + 5.0);
    painter.add(Shape::circle_filled(
        dot_center,
        4.5,
        Color32::from_rgba_unmultiplied(0xB9, 0xF2, 0xC9, 70),
    ));
    painter.add(Shape::circle_filled(dot_center, 2.0, Color32::WHITE));
}

/// Build the 64x64 RGBA window icon from the same vector logo, so the
/// Windows taskbar/title bar show the Sonora emerald waveform mark.
fn sonora_window_icon() -> egui::IconData {
    const SIZE: usize = 64;
    const SCALE: f32 = SIZE as f32 / 28.0;
    let mut rgba = vec![0u8; SIZE * SIZE * 4];
    // Render by rasterizing the same shapes into a raw buffer.
    fn put_pixel(rgba: &mut [u8], x: f32, y: f32, color: [u8; 4]) {
        let px = x.round() as usize;
        let py = y.round() as usize;
        if px < SIZE && py < SIZE {
            let idx = (py * SIZE + px) * 4;
            // Simple alpha blend over what's there.
            let a = color[3] as u32;
            let inv = 255 - a;
            for c in 0..3 {
                rgba[idx + c] = ((color[c] as u32 * a
                    + rgba[idx + c] as u32 * inv)
                    / 255) as u8;
            }
            rgba[idx + 3] = 255;
        }
    }
    let fill_rect = |rgba: &mut [u8], x0: f32, y0: f32, w: f32, h: f32, r: f32, color: [u8; 4]| {
        for y in (y0 * SCALE) as i32..((y0 + h) * SCALE) as i32 {
            for x in (x0 * SCALE) as i32..((x0 + w) * SCALE) as i32 {
                let fx = x as f32 / SCALE - x0;
                let fy = y as f32 / SCALE - y0;
                // Rounded-corner test.
                let corner_r = r;
                let near_corner_x = (fx < corner_r || fx > w - corner_r) && w > 2.0 * corner_r;
                let near_corner_y = (fy < corner_r || fy > h - corner_r) && h > 2.0 * corner_r;
                if near_corner_x && near_corner_y {
                    let cx = if fx < corner_r { corner_r } else { w - corner_r };
                    let cy = if fy < corner_r { corner_r } else { h - corner_r };
                    let dx = fx - cx;
                    let dy = fy - cy;
                    if dx * dx + dy * dy > corner_r * corner_r {
                        continue;
                    }
                }
                put_pixel(rgba, x as f32, y as f32, color);
            }
        }
    };
    let fill_circle = |rgba: &mut [u8], cx: f32, cy: f32, r: f32, color: [u8; 4]| {
        for y in ((cy - r) * SCALE) as i32..((cy + r) * SCALE) as i32 {
            for x in ((cx - r) * SCALE) as i32..((cx + r) * SCALE) as i32 {
                let dx = x as f32 / SCALE - cx;
                let dy = y as f32 / SCALE - cy;
                if dx * dx + dy * dy <= r * r {
                    put_pixel(rgba, x as f32, y as f32, color);
                }
            }
        }
    };
    let emerald_dark = [0x14u8, 0x8A, 0x3E, 255];
    let emerald = [0x1Du8, 0xB9, 0x54, 255];
    let white = [255u8, 255, 255, 255];
    let glow = [0xB9u8, 0xF2, 0xC9, 70];
    // Base square (gradient emulated: top half lighter).
    fill_rect(&mut rgba, 0.0, 0.0, 28.0, 14.0, 7.0, emerald);
    fill_rect(&mut rgba, 0.0, 14.0, 28.0, 14.0, 7.0, emerald_dark);
    // Bars (S-wave).
    let bars = [(9.25, 9.0), (15.25, 6.0), (21.25, 8.0)];
    for (bx, half_h) in bars {
        fill_rect(&mut rgba, bx, 14.0 - half_h, 3.5, half_h * 2.0, 2.0, white);
    }
    // Accent dot: glow then core.
    fill_circle(&mut rgba, 23.0, 5.0, 4.5, glow);
    fill_circle(&mut rgba, 23.0, 5.0, 2.0, white);
    egui::IconData {
        width: SIZE as u32,
        height: SIZE as u32,
        rgba,
    }
}

/// Load Windows **Segoe UI** as the PRIMARY proportional font, keeping all
/// egui built-in fonts in the fallback chain (so CJK text and symbols
/// continue rendering via `install_cjk_font_fallback`). Falls back cleanly
/// to egui's default font when `segoeui.ttf` isn't present.
fn install_segoe_ui_primary(ctx: &egui::Context) {
    let Ok(bytes) = std::fs::read(r"C:\Windows\Fonts\segoeui.ttf") else {
        eprintln!("fonts: segoeui.ttf not found; using egui default font");
        return;
    };
    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert(
        "segoe_ui".to_owned(),
        std::sync::Arc::new(egui::FontData::from_owned(bytes)),
    );
    // Index 0: Segoe UI is tried first for every proportional glyph; egui's
    // defaults follow as fallback.
    fonts
        .families
        .entry(egui::FontFamily::Proportional)
        .or_default()
        .insert(0, "segoe_ui".to_owned());
    ctx.set_fonts(fonts);
    eprintln!("fonts: Segoe UI primary loaded");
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
