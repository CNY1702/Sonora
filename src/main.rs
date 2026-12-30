#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]


mod app;
mod audio;
mod library;
mod lyrics;
mod persist;
mod radio;
mod recommend;
mod sources;
mod youtube;

use eframe::egui;
use egui::{Color32, Pos2, Rect, Shape};

/// Windows "Lines to scroll at a time" (Mouse属性 wheel setting), read
/// once at startup via SPI_GETWHEELSCROLLLINES. Values:
/// - default 3 when the API fails
/// - `u32::MAX` (-1) = "one page per notch" -> handled by the caller as a
///   full-viewport scroll (egui's Page unit is driven through
///   line_scroll_speed too, so we resolve it to the viewport height here).
#[cfg(windows)]
fn windows_wheel_scroll_lines() -> f32 {
    use windows::Win32::UI::WindowsAndMessaging::{
        SystemParametersInfoW, SPI_GETWHEELSCROLLLINES,
    };
    let mut lines: u32 = 3;
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETWHEELSCROLLLINES,
            0,
            Some((&mut lines as *mut u32).cast()),
            windows::Win32::UI::WindowsAndMessaging::SPIF_UPDATEINIFILE,
        )
    };
    if !ok.is_ok() {
        return 3.0;
    }
    // -1 (u32::MAX) means "scroll one page per notch". egui applies the
    // line multiplier to raw notches; a page is ~viewport height. We
    // don't know the viewport here, so approximate it with the app's
    // typical track-list viewport (~700 px) — far better than 40 px.
    if lines == u32::MAX {
        return 700.0 / 40.0 * 3.0; // ~3x the default notch distance
    }
    if lines == 0 {
        return 3.0;
    }
    lines as f32
}

fn install_crash_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if let Some(appdata) = std::env::var_os("APPDATA") {
            let dir = std::path::PathBuf::from(appdata).join("Sonora");
            let _ = std::fs::create_dir_all(&dir);
            let log_path = dir.join("crash.log");
            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let bt = std::backtrace::Backtrace::force_capture();
            let entry = format!("[{ts}] PANIC: {info}\nBacktrace:\n{bt}\n\n");
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&log_path)
            {
                let _ = f.write_all(entry.as_bytes());
            }
        }
        default_hook(info);
    }));
}

fn main() -> eframe::Result {
    install_crash_hook();
    // Restore the last window geometry saved in playback_state.json so
    // Sonora reopens at the size/position the user left it (1280x800
    // centered default on first run or when nothing was saved).
    let saved = crate::persist::load_playback_state().unwrap_or_default();
    // Min window size always applies (it does not constrain a maximized
    // window; winit only uses it to clamp the RESTORED frame). Start
    // HIDDEN and non-transparent: the window is only made visible (after
    // 4 rendered frames, see PlayerApp::update) once the dark UI and
    // maximized size are already painted, so Windows never shows a
    // white/bright flash at the wrong size on launch. with_transparent(false)
    // keeps the DWM surface opaque so no unpainted transparent frame can
    // flash through either.
    let mut viewport = egui::ViewportBuilder::default()
        .with_visible(false)
        .with_transparent(false)
        .with_min_inner_size([820.0, 560.0])
        .with_title("Sonora")
        .with_icon(sonora_window_icon());
    if saved.window_maximized {
        // Maximized: ONLY set the flag. Passing with_inner_size alongside
        // with_maximized makes winit on Windows constrain the client area
        // to that size even though the titlebar shows the maximized state
        // — with no inner size, Windows maximizes cleanly edge-to-edge
        // across the entire work area. No position either: a saved
        // restored position would offset the maximized frame.
        viewport = viewport.with_maximized(true);
    } else {
        // Normal restore: saved size (1280x800 default) + position.
        let width = saved.window_width.unwrap_or(1280.0).max(820.0);
        let height = saved.window_height.unwrap_or(800.0).max(560.0);
        viewport = viewport.with_inner_size([width, height]);
        if let (Some(x), Some(y)) = (saved.window_x, saved.window_y) {
            viewport = viewport.with_position(egui::pos2(x, y));
        }
    }

    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    let res = eframe::run_native(
        "rustify-player",
        options,
        Box::new(|cc| {
            // Paint the dark background BEFORE the first frame (the window
            // is spawned hidden, so these visuals are in place before
            // anything is ever shown): dark theme with panel/window fill
            // #121212 means the first shown frame is never bright/white.
            cc.egui_ctx.style_mut(|s| {
                s.visuals = egui::Visuals::dark();
                s.visuals.panel_fill = egui::Color32::from_rgb(18, 18, 18);
                s.visuals.window_fill = egui::Color32::from_rgb(18, 18, 18);
            });
            install_fonts(&cc.egui_ctx);
            app::PlayerApp::configure_style(&cc.egui_ctx);
            // Match mouse-wheel scroll speed to the OS "Lines to scroll at
            // a time" setting. winit delivers RAW notches as LineDelta
            // (it does NOT apply SPI_GETWHEELSCROLLLINES — verified in
            // winit-0.30.13 event_loop.rs), and egui multiplies each notch
            // by line_scroll_speed (default 40 px/line for all platforms).
            // One Windows "line" at Sonora's track-row height (56 px, see
            // playlist_detail_track_row) = the configured lines × 56, so:
            //   lines=3  -> 168 px/notch
            //   lines=6  -> 336 px/notch
            // No double-multiplication: we REPLACE egui's fixed 40, not
            // add to it. Persisted as a style/input option once here.
            let lines = windows_wheel_scroll_lines();
            cc.egui_ctx.memory_mut(|m| {
                m.options.input_options.line_scroll_speed = lines * 56.0;
            });
            Ok(Box::new(app::PlayerApp::new()))
        }),
    );
    // `on_exit` has already saved playback state, stopped audio, killed
    // child processes, and released keep-awake. Exit immediately so
    // lingering WASAPI/rodio or background threads cannot hang teardown.
    if res.is_ok() {
        std::process::exit(0);
    }
    res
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

/// Build the full font stack in ONE `FontDefinitions` and one `set_fonts`
/// call. Every stage appends to the same definitions; a later
/// `set_fonts(defaults)` would wipe earlier ones, so splitting this into
/// separate install functions would drop Segoe UI / CJK silently.
///
/// Chain per family (first font that has the glyph wins):
/// 1. Segoe UI (Windows primary, proportional only) — Latin UI text
/// 2. egui's built-in defaults
/// 3. Chinese CJK fallback (YaHei / SimSun / ...) — Han ideographs
/// 4. Korean fallback (Malgun Gothic / Gulim) — Hangul
/// 5. Japanese fallback (Yu Gothic / Meiryo) — kana + kanji variants
///
/// All system fonts are read from disk at startup (not bundled), and every
/// candidate is skipped gracefully when absent (non-Windows, stripped or
/// custom installs), so this never panics.
fn install_fonts(ctx: &egui::Context) {
    const SEGOE_UI: &str = r"C:\Windows\Fonts\segoeui.ttf";
    // Checked in order of typographic quality for Chinese UI text.
    const CHINESE_CANDIDATES: [&str; 5] = [
        r"C:\Windows\Fonts\msyh.ttc",     // Microsoft YaHei
        r"C:\Windows\Fonts\msyh.ttf",
        r"C:\Windows\Fonts\simsun.ttc",   // SimSun
        r"C:\Windows\Fonts\simhei.ttf",   // SimHei
        r"C:\Windows\Fonts\msgothic.ttc", // MS Gothic (Japanese fallback)
    ];
    // The Chinese fonts above lack Hangul, which renders as `□□□`.
    const KOREAN_CANDIDATES: [&str; 2] = [
        r"C:\Windows\Fonts\malgun.ttf", // Malgun Gothic (standard Korean)
        r"C:\Windows\Fonts\gulim.ttc",  // Gulim (older Korean fallback)
    ];

    // RAM NOTE: egui holds the FontDefinitions (and therefore every
    // FontData) alive for the whole process, and epaint's
    // ab_glyph_font_from_font_data CLONES the bytes when building the
    // ab_glyph font for the `Cow::Owned` path — doubling every font file
    // in RAM (msyh.ttc alone is 18 MB -> 36 MB). Leaking the bytes to
    // &'static and using FontData::from_static takes the Cow::Borrowed
    // path, which ab_glyph borrows WITHOUT cloning: exactly one copy per
    // font, alive for the process lifetime (which the fonts are anyway).
    fn read_font_static(path: &str) -> Option<&'static [u8]> {
        let bytes = std::fs::read(path).ok()?;
        let leaked: &'static [u8] = Box::leak(bytes.into_boxed_slice());
        Some(leaked)
    }

    let mut fonts = egui::FontDefinitions::default();
    let mut installed = Vec::new();

    // --- Segoe UI as proportional primary (index 0) ---
    if let Some(bytes) = read_font_static(SEGOE_UI) {
        fonts.font_data.insert(
            "segoe_ui".to_owned(),
            std::sync::Arc::new(egui::FontData::from_static(bytes)),
        );
        fonts
            .families
            .entry(egui::FontFamily::Proportional)
            .or_default()
            .insert(0, "segoe_ui".to_owned());
        installed.push(SEGOE_UI);
    } else {
        eprintln!("fonts: segoeui.ttf not found; using egui default font");
    }

    // --- CJK fallbacks, appended so Latin keeps the primary font ---
    for (key, candidates) in [
        ("cjk_fallback", &CHINESE_CANDIDATES[..]),
        ("korean_fallback", &KOREAN_CANDIDATES[..]),
    ] {
        let Some(path) = candidates
            .iter()
            .find(|p| std::path::Path::new(p).is_file())
        else {
            continue;
        };
        let Some(bytes) = read_font_static(path) else {
            eprintln!("fonts: cannot read {path}");
            continue;
        };
        fonts.font_data.insert(
            key.to_owned(),
            std::sync::Arc::new(egui::FontData::from_static(bytes)),
        );
        // .ttc files are font collections; egui reads face index 0 by default.
        for family in [
            egui::FontFamily::Proportional,
            egui::FontFamily::Monospace,
        ] {
            fonts
                .families
                .entry(family)
                .or_default()
                .push(key.to_owned());
        }
        installed.push(path);
    }
    // NOTE: the separate Japanese fallback font was removed — the Chinese
    // CJK font (MS YaHei / SimSun) already covers hiragana/katakana, so
    // the extra ~14-25 MB font file duplicated the coverage for this
    // app's use cases. (The msgothic.ttc entry in CHINESE_CANDIDATES
    // still covers a no-Chinese-font system.)

    ctx.set_fonts(fonts);
    if installed.is_empty() {
        eprintln!("fonts: no Windows system fonts loaded; CJK may show boxes");
    } else {
        eprintln!("fonts: loaded from {}", installed.join(", "));
    }
}
