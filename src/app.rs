//! Spotify-style UI: pure-black sidebar, `#121212` content with rounded cards,
//! custom-drawn album-art badges, pill seek/volume bars, and a centered
//! three-zone transport bar. All widgets are hand-painted; no default egui
//! blue survives.

use eframe::egui;
use eframe::egui::{
    Align2, Color32, FontId, Id, Key, Layout, Mesh, Pos2, Rect, Response, RichText, Sense, Shape,
    Stroke, TextureId, Ui, Vec2,
};

use crate::audio::{format_duration, AudioPlayer, Transport};
use crate::library::{placeholder_lyrics, Library, LyricLine, Playlist, Track};
use crate::sources::{placeholder_sources, Source};

// ---------------------------------------------------------------------------
// Palette
// ---------------------------------------------------------------------------

const SIDEBAR_BG: Color32 = Color32::from_rgb(0, 0, 0); // #000000
const MAIN_BG: Color32 = Color32::from_rgb(18, 18, 18); // #121212
const CARD_BG: Color32 = Color32::from_rgb(24, 24, 24); // #181818
const CARD_HOVER: Color32 = Color32::from_rgb(40, 40, 40); // #282828
const BOTTOM_BG: Color32 = Color32::from_rgb(0, 0, 0);
const BAR_BORDER: Color32 = Color32::from_rgb(40, 40, 40); // #282828
const ACCENT: Color32 = Color32::from_rgb(29, 185, 84); // #1DB954
const TEXT: Color32 = Color32::WHITE; // #FFFFFF
const TEXT_MUTED: Color32 = Color32::from_rgb(179, 179, 179); // #B3B3B3
const TEXT_FAINT: Color32 = Color32::from_rgb(105, 105, 105);
const LYRICS_BG: Color32 = Color32::from_rgb(30, 36, 43); // #1E242B
const TRACK_FILL: Color32 = Color32::from_rgb(69, 69, 69); // #454545
const BADGE_PALETTE: [(Color32, Color32); 6] = [
    (Color32::from_rgb(80, 155, 245), Color32::from_rgb(30, 60, 120)),
    (Color32::from_rgb(235, 90, 120), Color32::from_rgb(110, 20, 50)),
    (Color32::from_rgb(250, 190, 60), Color32::from_rgb(130, 85, 10)),
    (Color32::from_rgb(120, 200, 130), Color32::from_rgb(20, 80, 40)),
    (Color32::from_rgb(180, 120, 235), Color32::from_rgb(70, 30, 110)),
    (Color32::from_rgb(90, 200, 220), Color32::from_rgb(15, 70, 90)),
];

// ---------------------------------------------------------------------------
// App state
// ---------------------------------------------------------------------------

#[derive(Default, PartialEq, Clone, Copy)]
pub enum Page {
    #[default]
    Home,
    Tracks,
    Playlists,
    Sources,
}

pub struct PlayerApp {
    page: Page,
    library: Library,
    sources: Vec<Source>,
    lyrics: Vec<LyricLine>,
    player: AudioPlayer,
    current_track_id: Option<u32>,
    /// Playback queue for the upcoming audio backend.
    #[allow(dead_code)]
    queue: Vec<u32>,
    show_lyrics: bool,
    favorites: std::collections::HashSet<u32>,
    search_text: String,
    shuffle: bool,
    repeat: bool,
}

impl Default for PlayerApp {
    fn default() -> Self {
        Self {
            page: Page::Home,
            library: Library::placeholder(),
            sources: placeholder_sources(),
            lyrics: placeholder_lyrics(),
            player: AudioPlayer::default(),
            current_track_id: None,
            queue: Vec::new(),
            show_lyrics: true,
            favorites: std::collections::HashSet::new(),
            search_text: String::new(),
            shuffle: false,
            repeat: false,
        }
    }
}

impl PlayerApp {
    pub fn new() -> Self {
        Self::default()
    }

    /// Kill every trace of default egui blue and set typography/sizing.
    pub fn configure_style(ctx: &egui::Context) {
        let mut style = (*ctx.style()).clone();
        style.visuals = egui::Visuals::dark();
        style.visuals.panel_fill = MAIN_BG;
        style.visuals.window_fill = CARD_BG;
        style.visuals.extreme_bg_color = Color32::BLACK;
        style.visuals.faint_bg_color = CARD_BG;
        style.visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, TEXT_MUTED);
        style.visuals.widgets.inactive.bg_fill = CARD_BG;
        style.visuals.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, TEXT_MUTED);
        style.visuals.widgets.hovered.bg_fill = CARD_HOVER;
        style.visuals.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, TEXT);
        style.visuals.widgets.active.bg_fill = ACCENT;
        style.visuals.widgets.active.fg_stroke = Stroke::new(1.0_f32, Color32::BLACK);
        style.visuals.widgets.open.bg_fill = CARD_BG;
        style.visuals.widgets.open.fg_stroke = Stroke::new(1.0_f32, TEXT);
        style.visuals.selection.bg_fill = Color32::from_rgb(24, 60, 38);
        style.visuals.selection.stroke = Stroke::new(1.0_f32, ACCENT);
        style.visuals.hyperlink_color = ACCENT;

        // Typography hierarchy.
        use egui::{FontFamily, TextStyle};
        let mut text_styles = std::collections::BTreeMap::new();
        for (style, size) in [
            (TextStyle::Heading, 24.0),
            (TextStyle::Body, 15.0),
            (TextStyle::Button, 14.0),
            (TextStyle::Small, 12.5),
            (TextStyle::Monospace, 13.0),
        ] {
            text_styles.insert(style, FontId::new(size, FontFamily::Proportional));
        }
        style.text_styles = text_styles;

        style.spacing.item_spacing = Vec2::new(8.0, 8.0);
        style.spacing.button_padding = Vec2::new(12.0, 8.0);
        ctx.set_style(style);
    }

    fn current_track(&self) -> Option<&Track> {
        self.current_track_id.and_then(|id| self.library.track(id))
    }

    fn play_track(&mut self, id: u32) {
        if let Some(track) = self.library.track(id) {
            self.current_track_id = Some(id);
            self.player.load(track.duration_secs);
            self.player.play();
        }
    }

    fn filtered_tracks(&self) -> Vec<Track> {
        let query = self.search_text.trim().to_lowercase();
        if query.is_empty() {
            return self.library.tracks.clone();
        }
        self.library
            .tracks
            .iter()
            .filter(|t| {
                t.title.to_lowercase().contains(&query)
                    || t.artist.to_lowercase().contains(&query)
                    || t.album.to_lowercase().contains(&query)
            })
            .cloned()
            .collect()
    }

    fn skip_next(&mut self) {
        let ids: Vec<u32> = self.filtered_tracks().iter().map(|t| t.id).collect();
        if ids.is_empty() {
            return;
        }
        let next = match self.current_track_id {
            Some(id) if ids.contains(&id) => {
                let pos = ids.iter().position(|&x| x == id).unwrap();
                ids[(pos + 1) % ids.len()]
            }
            _ => ids[0],
        };
        self.play_track(next);
    }

    fn skip_previous(&mut self) {
        if self.player.position.as_secs() > 3 {
            self.player.seek(0.0);
            return;
        }
        let ids: Vec<u32> = self.filtered_tracks().iter().map(|t| t.id).collect();
        if ids.is_empty() {
            return;
        }
        let prev = match self.current_track_id {
            Some(id) if ids.contains(&id) => {
                let pos = ids.iter().position(|&x| x == id).unwrap();
                ids[(pos + ids.len() - 1) % ids.len()]
            }
            _ => ids[0],
        };
        self.play_track(prev);
    }
}

// ---------------------------------------------------------------------------
// Custom-drawn widgets
// ---------------------------------------------------------------------------

/// Deterministic dual-tone gradient square with initials — no image files.
fn album_badge(painter: &egui::Painter, rect: Rect, seed_text: &str) {
    let seed = seed_text.bytes().map(u32::from).sum::<u32>();
    let (top, bottom) = BADGE_PALETTE[(seed % BADGE_PALETTE.len() as u32) as usize];

    // Rounded-octagon perimeter (chamfered corners), fan-triangulated from the
    // center with per-vertex vertical gradient interpolation.
    let r = (rect.height() * 0.16).clamp(4.0, 10.0);
    let (l, t, rr, b) = (rect.left(), rect.top(), rect.right(), rect.bottom());
    let pts = [
        Pos2::new(l + r, t),
        Pos2::new(rr - r, t),
        Pos2::new(rr, t + r),
        Pos2::new(rr, b - r),
        Pos2::new(rr - r, b),
        Pos2::new(l + r, b),
        Pos2::new(l, b - r),
        Pos2::new(l, t + r),
    ];
    let lerp_color = |y: f32| {
        let f = ((y - t) / (b - t).max(1e-6)).clamp(0.0, 1.0);
        Color32::from_rgb(
            (top.r() as f32 + (bottom.r() as f32 - top.r() as f32) * f) as u8,
            (top.g() as f32 + (bottom.g() as f32 - top.g() as f32) * f) as u8,
            (top.b() as f32 + (bottom.b() as f32 - top.b() as f32) * f) as u8,
        )
    };
    let center = rect.center();
    let mut mesh = Mesh::with_texture(TextureId::Managed(0));
    mesh.colored_vertex(center, lerp_color(center.y));
    for p in pts {
        mesh.colored_vertex(p, lerp_color(p.y));
    }
    let n = pts.len() as u32;
    for i in 0..n {
        mesh.add_triangle(0, 1 + i, 1 + (i + 1) % n);
    }
    painter.add(Shape::Mesh(mesh.into()));

    // Monogram from the first two meaningful words of the title
    // ("Neon Corridor" -> "NC", "Rust & Rainfall" -> "RF").
    let initials: String = {
        let words: Vec<&str> = seed_text
            .split_whitespace()
            .filter(|w| !w.trim_matches(|c: char| !c.is_alphanumeric()).is_empty())
            .collect();
        match words.as_slice() {
            [a] => a.chars().take(2).collect::<String>().to_uppercase(),
            [a, b, ..] => {
                let mut m: String = String::new();
                m.extend(a.chars().take(1));
                m.extend(b.chars().take(1));
                m.to_uppercase()
            }
            [] => "♪".to_owned(),
        }
    };
    painter.text(
        rect.center(),
        Align2::CENTER_CENTER,
        initials,
        FontId::proportional(rect.height() * 0.34),
        Color32::WHITE,
    );
}

/// Rounded icon button; returns `true` when clicked.
fn icon_button(ui: &mut Ui, icon: &str, size: f32, color: Color32, hover_color: Color32) -> bool {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(size), Sense::click());
    let hovered = response.hovered();
    if hovered {
        ui.painter()
            .add(Shape::rect_filled(rect, egui::CornerRadius::same((size * 0.3) as u8), CARD_HOVER));
    }
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        icon,
        FontId::proportional(size * 0.55),
        if hovered { hover_color } else { color },
    );
    response.clicked()
}

/// Paint a pill bar (seek/volume) into `rect` (the interactive area).
/// `track_height` is the resting bar thickness; the thumb is a 14px circle.
fn draw_pill_bar(painter: &egui::Painter, rect: Rect, frac: f32, hovered: bool, track_height: f32) {
    let frac = frac.clamp(0.0, 1.0);
    let radius = (track_height / 2.0) as u8;
    let track_rect = Rect::from_center_size(rect.center(), Vec2::new(rect.width(), track_height));
    painter.add(Shape::rect_filled(track_rect, egui::CornerRadius::same(radius), TRACK_FILL));
    if frac > 0.0 {
        let fill_rect = Rect::from_min_max(
            track_rect.left_center(),
            track_rect.right_center() - Vec2::new(track_rect.width() * (1.0 - frac), 0.0),
        );
        painter.add(Shape::rect_filled(
            fill_rect,
            egui::CornerRadius::same(radius),
            if hovered { ACCENT } else { Color32::WHITE },
        ));
    }
    // 14px-diameter circular thumb at the fill position (always visible).
    painter.add(Shape::circle_filled(
        Pos2 {
            x: track_rect.left() + track_rect.width() * frac,
            y: track_rect.center().y,
        },
        7.0,
        if hovered { ACCENT } else { Color32::WHITE },
    ));
}

/// Map a drag/click on `rect` to a 0..1 fraction.
fn bar_fraction_from_response(ui: &Ui, response: &Response, rect: Rect) -> Option<f32> {
    if (response.dragged() || response.clicked()) && true {
        if let Some(pos) = response.interact_pointer_pos() {
            let inner = rect.shrink(4.0);
            let _ = ui;
            return Some(((pos.x - inner.left()) / inner.width().max(1.0)).clamp(0.0, 1.0));
        }
    }
    None
}

/// Rounded navigation chevron button (`‹` / `›`).
fn nav_button(ui: &mut Ui, dir: &str) -> bool {
    let size = 34.0;
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(size), Sense::click());
    let hovered = response.hovered();
    ui.painter().add(Shape::rect_filled(
        rect,
        egui::CornerRadius::same((size / 2.0) as u8),
        if hovered { CARD_HOVER } else { CARD_BG },
    ));
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        dir,
        FontId::proportional(19.0),
        if hovered { TEXT } else { TEXT_MUTED },
    );
    response.clicked()
}

/// Sidebar nav row with a green active indicator bar.
fn sidebar_item(ui: &mut Ui, icon: &str, label: &str, selected: bool) -> bool {
    let height = 40.0;
    let (rect, response) =
        ui.allocate_exact_size(Vec2::new(ui.available_width(), height), Sense::click());
    let hovered = response.hovered();
    if selected {
        let indicator = Rect::from_min_max(
            Pos2::new(rect.left(), rect.top() + 9.0),
            Pos2::new(rect.left() + 3.0, rect.bottom() - 9.0),
        );
        ui.painter().add(Shape::rect_filled(indicator, egui::CornerRadius::same(2), ACCENT));
    }
    ui.painter().text(
        Pos2::new(rect.left() + 16.0, rect.center().y),
        Align2::LEFT_CENTER,
        format!("{icon}  {label}"),
        FontId::proportional(15.0),
        if selected || hovered { TEXT } else { TEXT_MUTED },
    );
    response.clicked()
}

/// Search pill with magnifier icon, placeholder, and click-to-type input.
fn search_pill(ui: &mut Ui, search_text: &mut String) {
    let width = 360.0_f32.min(ui.available_width() * 0.75);
    let height = 38.0;
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, height), Sense::click());
    let focused = ui.memory(|m| m.has_focus(response.id));
    let bg = if focused || !search_text.is_empty() {
        CARD_BG
    } else {
        Color32::from_rgb(28, 28, 28)
    };
    ui.painter().add(Shape::rect_filled(rect, egui::CornerRadius::same((height / 2.0) as u8), bg));
    ui.painter().text(
        Pos2::new(rect.left() + 16.0, rect.center().y),
        Align2::LEFT_CENTER,
        "🔍",
        FontId::proportional(15.0),
        TEXT_MUTED,
    );
    let (shown, color) = if search_text.is_empty() {
        ("What do you want to play?", TEXT_FAINT)
    } else {
        (search_text.as_str(), TEXT)
    };
    ui.painter().text(
        Pos2::new(rect.left() + 44.0, rect.center().y),
        Align2::LEFT_CENTER,
        shown,
        FontId::proportional(14.0),
        color,
    );
    if response.clicked() {
        ui.memory_mut(|m| m.request_focus(response.id));
    }
    if focused {
        let events = ui.input(|i| i.events.clone());
        for event in events {
            match event {
                egui::Event::Text(s) => search_text.push_str(&s),
                egui::Event::Key {
                    key: Key::Backspace,
                    ..
                } => {
                    search_text.pop();
                }
                egui::Event::Key {
                    key: Key::Escape, ..
                } => {
                    ui.memory_mut(|m| m.surrender_focus(response.id));
                }
                _ => {}
            }
        }
    }
}

/// Horizontal divider in the sidebar/border color.
fn hline(ui: &mut Ui) {
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 1.0), Sense::hover());
    ui.painter().line_segment(
        [rect.left_center(), rect.right_center()],
        Stroke::new(1.0_f32, BAR_BORDER),
    );
}

// ---------------------------------------------------------------------------
// Layout root
// ---------------------------------------------------------------------------

impl eframe::App for PlayerApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.player.tick();

        // Space toggles play/pause (unless the search field has focus).
        if ctx.input(|i| i.key_pressed(Key::Space)) && !ctx.wants_keyboard_input() {
            match self.player.transport {
                Transport::Playing => self.player.pause(),
                _ if self.current_track_id.is_some() => self.player.play(),
                _ => {
                    if let Some(first) = self.library.tracks.first().map(|t| t.id) {
                        self.play_track(first);
                    }
                }
            }
        }

        self.draw_bottom_bar(ctx);
        if self.show_lyrics {
            self.draw_lyrics_panel(ctx);
        }
        self.draw_sidebar(ctx);
        self.draw_main(ctx);
    }
}

// ---------------------------------------------------------------------------
// Panels
// ---------------------------------------------------------------------------

impl PlayerApp {
    const BAR_HEIGHT: f32 = 104.0;

    fn draw_main(&mut self, ctx: &egui::Context) {
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(MAIN_BG)
                    .inner_margin(egui::Margin::symmetric(18, 16)),
            )
            .show(ctx, |ui| {
                // --- Top header bar ---
                ui.horizontal(|ui| {
                    nav_button(ui, "‹");
                    ui.add_space(4.0);
                    nav_button(ui, "›");
                    ui.add_space(12.0);
                    search_pill(ui, &mut self.search_text);
                });
                ui.add_space(16.0);

                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        match self.page {
                            Page::Home => self.home_page(ui),
                            Page::Tracks => self.tracks_page(ui),
                            Page::Playlists => self.playlists_page(ui),
                            Page::Sources => self.sources_page(ui),
                        }
                        ui.add_space(16.0);
                    });
            });
    }

    fn draw_sidebar(&mut self, ctx: &egui::Context) {
        egui::SidePanel::left("sidebar")
            .frame(
                egui::Frame::new()
                    .fill(SIDEBAR_BG)
                    .inner_margin(egui::Margin::symmetric(18, 16)),
            )
            .default_width(230.0)
            .width_range(200.0..=300.0)
            .resizable(true)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("rustify").size(22.0).color(TEXT).strong());
                });
                ui.add_space(16.0);

                for (page, icon, label) in [
                    (Page::Home, "🏠", "Home"),
                    (Page::Tracks, "🎵", "Tracks"),
                    (Page::Sources, "💽", "Sources"),
                ] {
                    if sidebar_item(ui, icon, label, self.page == page) {
                        self.page = page;
                    }
                }
                ui.add_space(16.0);
                hline(ui);
                ui.add_space(16.0);

                // --- Your Library ---
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Your Library").color(TEXT).strong().size(15.0));
                    ui.with_layout(Layout::right_to_left(egui::Align::Center), |ui| {
                        if icon_button(ui, "+", 26.0, TEXT_MUTED, TEXT) {
                            let name = format!("New Playlist {}", self.library.playlists.len() + 1);
                            self.library.playlists.push(Playlist {
                                name,
                                track_ids: vec![],
                            });
                        }
                    });
                });
                ui.add_space(8.0);

                for i in 0..self.library.playlists.len() {
                    let playlist = self.library.playlists[i].clone();
                    if sidebar_playlist_card(ui, &playlist) {
                        self.page = Page::Playlists;
                    }
                    ui.add_space(4.0);
                }
            });
    }

    fn draw_lyrics_panel(&mut self, ctx: &egui::Context) {
        let track_title = self.current_track().map(|t| t.title.clone());
        let pos = self.player.position.as_secs() as u32;
        egui::SidePanel::right("lyrics_panel")
            .frame(
                egui::Frame::new()
                    .fill(LYRICS_BG)
                    .inner_margin(egui::Margin::symmetric(18, 16)),
            )
            .default_width(280.0)
            .width_range(240.0..=360.0)
            .resizable(true)
            .show(ctx, |ui| {
                ui.label(RichText::new("Lyrics").size(20.0).strong().color(TEXT));
                if let Some(title) = &track_title {
                    ui.label(RichText::new(title).small().color(TEXT_MUTED));
                }
                ui.add_space(16.0);
                hline(ui);
                ui.add_space(16.0);

                if track_title.is_none() {
                    ui.label(
                        RichText::new("Play a track to see synced lyrics")
                            .color(TEXT_MUTED),
                    );
                    return;
                }
                let active_idx = self
                    .lyrics
                    .iter()
                    .rposition(|l| l.time_secs <= pos)
                    .map(|i| i as i64)
                    .unwrap_or(-1);
                for (i, line) in self.lyrics.iter().enumerate() {
                    if i as i64 == active_idx {
                        ui.label(RichText::new(&line.text).size(18.0).strong().color(TEXT));
                    } else if (i as i64) < active_idx {
                        ui.label(RichText::new(&line.text).size(15.0).color(TEXT_MUTED));
                    } else {
                        ui.label(RichText::new(&line.text).size(15.0).color(TEXT_FAINT));
                    }
                    ui.add_space(6.0);
                }
            });
    }

    // --- Bottom transport bar: three zones (30% / 40% / 30%) ---
    fn draw_bottom_bar(&mut self, ctx: &egui::Context) {
        let now_playing = self.current_track().cloned();
        let is_fav = self
            .current_track_id
            .map(|id| self.favorites.contains(&id))
            .unwrap_or(false);
        let playing = self.player.transport == Transport::Playing;
        let pos_fraction = self.player.position_fraction();
        let volume = self.player.volume;
        let cur_time = format_duration(self.player.position);
        let dur_time = format_duration(self.player.duration);
        let shuffle = self.shuffle;
        let repeat = self.repeat;

        egui::TopBottomPanel::bottom("playback_bar")
            .frame(
                egui::Frame::new()
                    .fill(BOTTOM_BG)
                    .stroke(Stroke::new(1.0_f32, BAR_BORDER))
                    .inner_margin(egui::Margin::symmetric(24, 14)),
            )
            .exact_height(Self::BAR_HEIGHT)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let total = ui.available_width();
                    let left_w = (total * 0.30).max(200.0);
                    let right_w = (total * 0.30).max(190.0);
                    let zone_h = Self::BAR_HEIGHT - 30.0;

                    // ---- LEFT (30%): now playing ----
                    let (lrect, _) =
                        ui.allocate_exact_size(Vec2::new(left_w, zone_h), Sense::hover());
                    if let Some(track) = &now_playing {
                        let badge = Rect::from_min_size(
                            Pos2::new(lrect.left() + 6.0, lrect.center().y - 32.0),
                            Vec2::splat(64.0),
                        );
                        album_badge(ui.painter(), badge, &track.title);
                        let text_x = badge.right() + 14.0;
                        let title_w = (lrect.right() - text_x - 40.0).max(60.0);
                        let title_galley = ui.painter().layout(
                            truncate(&track.title, title_w / 8.0),
                            FontId::proportional(16.0),
                            TEXT,
                            f32::INFINITY,
                        );
                        ui.painter().galley(
                            Pos2::new(text_x, lrect.center().y - 14.0),
                            title_galley.clone(),
                            TEXT,
                        );
                        ui.painter().text(
                            Pos2::new(text_x, lrect.center().y + 12.0),
                            Align2::LEFT_CENTER,
                            truncate(&track.artist, title_w / 6.8),
                            FontId::proportional(13.5),
                            TEXT_MUTED,
                        );
                        // Heart toggle right next to the text stack (16px gap).
                        let text_end = text_x + title_galley.size().x;
                        let heart_center = Pos2::new(text_end + 16.0 + 10.0, lrect.center().y);
                        let heart_rect = Rect::from_center_size(heart_center, Vec2::splat(32.0));
                        let heart_resp =
                            ui.interact(heart_rect, Id::new("heart-nowplaying"), Sense::click());
                        ui.painter().text(
                            heart_center,
                            Align2::CENTER_CENTER,
                            if is_fav { "♥" } else { "♡" },
                            FontId::proportional(20.0),
                            if is_fav { ACCENT } else { TEXT_MUTED },
                        );
                        if heart_resp.clicked() {
                            if let Some(id) = self.current_track_id {
                                if self.favorites.contains(&id) {
                                    self.favorites.remove(&id);
                                } else {
                                    self.favorites.insert(id);
                                }
                            }
                        }
                    } else {
                        // Idle placeholder: muted 64x64 rounded square with a
                        // music note, mirroring the active-layout geometry.
                        let badge = Rect::from_min_size(
                            Pos2::new(lrect.left() + 6.0, lrect.center().y - 32.0),
                            Vec2::splat(64.0),
                        );
                        ui.painter().add(Shape::rect_filled(
                            badge,
                            egui::CornerRadius::same(6),
                            CARD_BG,
                        ));
                        ui.painter().text(
                            badge.center(),
                            Align2::CENTER_CENTER,
                            "♪",
                            FontId::proportional(24.0),
                            TEXT_FAINT,
                        );
                        let text_x = badge.right() + 14.0;
                        ui.painter().text(
                            Pos2::new(text_x, lrect.center().y - 14.0),
                            Align2::LEFT_CENTER,
                            "Ready to play",
                            FontId::proportional(16.0),
                            TEXT_MUTED,
                        );
                        ui.painter().text(
                            Pos2::new(text_x, lrect.center().y + 12.0),
                            Align2::LEFT_CENTER,
                            "Select any track",
                            FontId::proportional(13.5),
                            TEXT_FAINT,
                        );
                    }

                    // ---- CENTER (40%): controls + seek bar ----
                    let (crect, _) =
                        ui.allocate_exact_size(Vec2::new(total - left_w - right_w, zone_h), Sense::hover());
                    let ccy = crect.center().y;
                    // Control row, centered. Icons 18px, play 46px, 22px gaps.
                    let icons: [(&str, f32); 5] = [
                        ("🔀", 18.0),
                        ("⏮", 18.0),
                        ("PLAY", 46.0),
                        ("⏭", 18.0),
                        ("🔁", 18.0),
                    ];
                    let gaps = [22.0_f32; 5];
                    let icons_w: f32 = icons.iter().map(|i| i.1).sum::<f32>() + gaps.iter().sum::<f32>() - 4.0;
                    let mut x = crect.center().x - icons_w / 2.0;
                    let mut play_clicked = false;
                    for (idx, (icon, size)) in icons.iter().enumerate() {
                        let (icon, size) = (*icon, *size);
                        let gap = if idx < gaps.len() { gaps[idx] } else { 22.0 };
                        if icon == "PLAY" {
                            let btn_rect = Rect::from_center_size(
                                Pos2::new(x + size / 2.0, ccy - 12.0),
                                Vec2::splat(size),
                            );
                            let resp = ui.interact(btn_rect, Id::new("play-pause"), Sense::click());
                            let radius = if resp.hovered() { size / 2.0 + 2.0 } else { size / 2.0 };
                            ui.painter().add(Shape::circle_filled(
                                btn_rect.center(),
                                radius,
                                Color32::WHITE,
                            ));
                            let glyph = if playing { "⏸" } else { "▶" };
                            ui.painter().text(
                                Pos2 {
                                    // Nudge the play triangle 1.5px right so it
                                    // sits optically centered in the circle.
                                    x: btn_rect.center().x + if playing { 0.0 } else { 1.5 },
                                    y: btn_rect.center().y,
                                },
                                Align2::CENTER_CENTER,
                                glyph,
                                FontId::proportional(if playing { 20.0 } else { 18.0 }),
                                Color32::from_rgb(12, 12, 12),
                            );
                            play_clicked = resp.clicked();
                        } else {
                            let btn_rect = Rect::from_center_size(
                                Pos2::new(x + size / 2.0, ccy - 12.0),
                                Vec2::splat(size + 10.0),
                            );
                            let id = match icon {
                                "🔀" => Id::new("shuffle"),
                                "⏮" => Id::new("prev"),
                                "⏭" => Id::new("next"),
                                _ => Id::new("repeat"),
                            };
                            let resp = ui.interact(btn_rect, id, Sense::click());
                            let active = match icon {
                                "🔀" => shuffle,
                                "🔁" => repeat,
                                _ => false,
                            };
                            let color = if active {
                                ACCENT
                            } else if resp.hovered() {
                                TEXT
                            } else {
                                TEXT_MUTED
                            };
                            ui.painter().text(
                                btn_rect.center(),
                                Align2::CENTER_CENTER,
                                icon,
                                FontId::proportional(size),
                                color,
                            );
                            match icon {
                                "🔀" => {
                                    if resp.clicked() {
                                        self.shuffle = !self.shuffle;
                                    }
                                }
                                "🔁" => {
                                    if resp.clicked() {
                                        self.repeat = !self.repeat;
                                    }
                                }
                                "⏮" => {
                                    if resp.clicked() {
                                        self.skip_previous();
                                    }
                                }
                                "⏭" => {
                                    if resp.clicked() {
                                        self.skip_next();
                                    }
                                }
                                _ => {}
                            }
                        }
                        x += size + gap;
                    }
                    if play_clicked {
                        match self.player.transport {
                            Transport::Playing => self.player.pause(),
                            _ if self.current_track_id.is_some() => self.player.play(),
                            _ => {
                                if let Some(first) = self.library.tracks.first().map(|t| t.id) {
                                    self.play_track(first);
                                }
                            }
                        }
                    }
                    // Seek bar flanked by timestamps: 6px tall, up to 620px
                    // wide, comfortably filling the center column.
                    let time_font = FontId::proportional(12.5);
                    let bar_y = ccy + 26.0;
                    let bar_w = (crect.width() - 110.0).max(60.0).min(620.0);
                    let bar_left = crect.center().x - (bar_w + 100.0) / 2.0 + 44.0;
                    ui.painter().text(
                        Pos2::new(bar_left - 8.0, bar_y),
                        Align2::RIGHT_CENTER,
                        &cur_time,
                        time_font.clone(),
                        TEXT_MUTED,
                    );
                    let seek_rect =
                        Rect::from_center_size(Pos2::new(bar_left + bar_w / 2.0, bar_y), Vec2::new(bar_w, 12.0));
                    let seek_resp = ui.interact(seek_rect, Id::new("seek"), Sense::click_and_drag());
                    draw_pill_bar(ui.painter(), seek_rect, pos_fraction, seek_resp.hovered(), 6.0);
                    if let Some(f) = bar_fraction_from_response(ui, &seek_resp, seek_rect) {
                        self.player.seek(f);
                    }
                    ui.painter().text(
                        Pos2::new(seek_rect.right() + 8.0, bar_y),
                        Align2::LEFT_CENTER,
                        &dur_time,
                        time_font,
                        TEXT_MUTED,
                    );

                    // ---- RIGHT (30%): lyrics toggle + volume ----
                    let (rrect, _) =
                        ui.allocate_exact_size(Vec2::new(right_w, zone_h), Sense::hover());
                    // Reserve 24px of empty space at the far right edge so the
                    // volume track never touches the window border.
                    let content_right = rrect.right() - 24.0;
                    let vol_bar_w = 130.0;
                    let vol_rect = Rect::from_center_size(
                        Pos2::new(content_right - vol_bar_w / 2.0, rrect.center().y),
                        Vec2::new(vol_bar_w, 16.0),
                    );
                    // Speaker icon: click to toggle mute.
                    let spk_center = Pos2::new(vol_rect.left() - 22.0, rrect.center().y);
                    let spk_rect = Rect::from_center_size(spk_center, Vec2::splat(30.0));
                    let spk_resp = ui.interact(spk_rect, Id::new("mute"), Sense::click());
                    ui.painter().text(
                        spk_center,
                        Align2::CENTER_CENTER,
                        if self.player.muted { "🔇" } else { "🔊" },
                        FontId::proportional(19.0),
                        if spk_resp.hovered() { TEXT } else { TEXT_MUTED },
                    );
                    if spk_resp.clicked() {
                        self.player.muted = !self.player.muted;
                    }
                    // Lyrics toggle icon (16px left of the speaker).
                    let lyr_center = Pos2::new(spk_center.x - 35.0, rrect.center().y);
                    let lyr_rect = Rect::from_center_size(lyr_center, Vec2::splat(30.0));
                    let lyr_resp = ui.interact(lyr_rect, Id::new("lyrics-toggle"), Sense::click());
                    ui.painter().text(
                        lyr_center,
                        Align2::CENTER_CENTER,
                        "🎤",
                        FontId::proportional(19.0),
                        if self.show_lyrics { ACCENT } else { TEXT_MUTED },
                    );
                    if lyr_resp.clicked() {
                        self.show_lyrics = !self.show_lyrics;
                    }
                    // Volume pill bar matching the seek bar; muted shows empty.
                    let vol_resp = ui.interact(vol_rect, Id::new("volume"), Sense::click_and_drag());
                    let shown_vol = if self.player.muted { 0.0 } else { volume };
                    draw_pill_bar(ui.painter(), vol_rect, shown_vol, vol_resp.hovered(), 6.0);
                    if let Some(f) = bar_fraction_from_response(ui, &vol_resp, vol_rect) {
                        self.player.volume = f;
                        if self.player.muted {
                            self.player.muted = false;
                        }
                    }
                });
            });
    }
}

/// Truncate a string to roughly `max_chars` with an ellipsis.
fn truncate(s: &str, max_chars: f32) -> String {
    let max = max_chars.max(4.0) as usize;
    if s.chars().count() <= max {
        s.to_owned()
    } else {
        let cut: String = s.chars().take(max - 1).collect();
        format!("{cut}…")
    }
}

// ---------------------------------------------------------------------------
// Page content
// ---------------------------------------------------------------------------

impl PlayerApp {
    fn home_page(&mut self, ui: &mut Ui) {
        ui.label(RichText::new("Good evening").size(26.0).strong().color(TEXT));
        ui.add_space(4.0);
        ui.label(RichText::new("Quick picks from your library").color(TEXT_MUTED));
        ui.add_space(14.0);

        let tracks = self.filtered_tracks();
        let card_w = (ui.available_width() - 12.0) / 2.0;
        for chunk in tracks.chunks(2) {
            ui.horizontal(|ui| {
                for track in chunk {
                    if let Some(id) = home_card(ui, track, card_w, self.current_track_id == Some(track.id)) {
                        self.play_track(id);
                    }
                }
            });
            ui.add_space(12.0);
        }
    }

    fn tracks_page(&mut self, ui: &mut Ui) {
        ui.label(RichText::new("Tracks").size(26.0).strong().color(TEXT));
        ui.add_space(4.0);
        let count = self.filtered_tracks().len();
        ui.label(RichText::new(format!("{count} tracks")).color(TEXT_MUTED));
        ui.add_space(12.0);

        let tracks = self.filtered_tracks();
        let favorites = self.favorites.clone();
        for (i, track) in tracks.iter().enumerate() {
            match track_row(ui, i + 1, track, self.current_track_id == Some(track.id), &favorites) {
                RowAction::Play(id) => self.play_track(id),
                RowAction::ToggleFavorite(id) => {
                    if self.favorites.contains(&id) {
                        self.favorites.remove(&id);
                    } else {
                        self.favorites.insert(id);
                    }
                }
                RowAction::None => {}
            }
            ui.add_space(2.0);
        }
    }

    fn playlists_page(&mut self, ui: &mut Ui) {
        ui.label(RichText::new("Playlists").size(26.0).strong().color(TEXT));
        ui.add_space(12.0);

        let card_w = (ui.available_width() - 12.0) / 2.0;
        for i in 0..self.library.playlists.len() {
            let playlist = self.library.playlists[i].clone();
            let previews: Vec<String> = playlist
                .track_ids
                .iter()
                .filter_map(|id| self.library.track(*id))
                .take(3)
                .map(|t| format!("• {} — {}", t.title, t.artist))
                .collect();
            if let Some(id) = playlist_grid_card(ui, &playlist, &previews, card_w) {
                self.play_track(id);
            }
            ui.add_space(6.0);
        }
    }

    fn sources_page(&mut self, ui: &mut Ui) {
        ui.label(RichText::new("Sources").size(26.0).strong().color(TEXT));
        ui.add_space(6.0);
        ui.label(
            RichText::new(
                "Pure Rust only — no external binaries, WebView2, FFmpeg, or database servers.",
            )
            .small()
            .color(TEXT_MUTED),
        );
        ui.add_space(12.0);

        let sources = self.sources.clone();
        for source in &sources {
            source_row(ui, source);
            ui.add_space(4.0);
        }
    }
}

// ---------------------------------------------------------------------------
// Cards & rows
// ---------------------------------------------------------------------------

enum RowAction {
    None,
    Play(u32),
    ToggleFavorite(u32),
}

/// 2-column quick-pick card with a 56x56 badge and hover play button.
fn home_card(ui: &mut Ui, track: &Track, width: f32, is_current: bool) -> Option<u32> {
    let height = 64.0;
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, height), Sense::click());
    let hovered = response.hovered();
    ui.painter().add(Shape::rect_filled(
        rect,
        egui::CornerRadius::same(6),
        if hovered { CARD_HOVER } else { CARD_BG },
    ));
    let badge = Rect::from_min_size(rect.left_top() + Vec2::new(4.0, 4.0), Vec2::splat(56.0));
    album_badge(ui.painter(), badge, &track.title);
    let text_x = badge.right() + 12.0;
    ui.painter().text(
        Pos2::new(text_x, rect.center().y - 10.0),
        Align2::LEFT_CENTER,
        truncate(&track.title, (rect.right() - text_x - 60.0) / 7.5),
        FontId::proportional(15.0),
        if is_current { ACCENT } else { TEXT },
    );
    ui.painter().text(
        Pos2::new(text_x, rect.center().y + 10.0),
        Align2::LEFT_CENTER,
        truncate(&track.artist, (rect.right() - text_x - 60.0) / 6.5),
        FontId::proportional(12.5),
        TEXT_MUTED,
    );
    // Hover-only circular green play button.
    if hovered {
        let btn_center = Pos2::new(rect.right() - 26.0, rect.bottom() - 26.0);
        ui.painter()
            .add(Shape::circle_filled(btn_center, 18.0, ACCENT));
        ui.painter().text(
            Pos2::new(btn_center.x + 2.0, btn_center.y),
            Align2::CENTER_CENTER,
            "▶",
            FontId::proportional(15.0),
            Color32::from_rgb(8, 12, 8),
        );
    }
    response.clicked().then(|| track.id)
}

/// Full-width track list row with a 48x48 badge, heart, and duration.
fn track_row(
    ui: &mut Ui,
    index: usize,
    track: &Track,
    is_current: bool,
    favorites: &std::collections::HashSet<u32>,
) -> RowAction {
    let height = 56.0;
    let width = ui.available_width();
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, height), Sense::click());
    let hovered = response.hovered();
    if hovered {
        ui.painter()
            .add(Shape::rect_filled(rect, egui::CornerRadius::same(6), CARD_HOVER));
    }
    let badge = Rect::from_min_size(
        Pos2::new(rect.left() + 8.0, rect.center().y - 24.0),
        Vec2::splat(48.0),
    );
    album_badge(ui.painter(), badge, &track.title);

    let text_x = badge.right() + 14.0;
    ui.painter().text(
        Pos2::new(rect.left() + 2.0, rect.center().y),
        Align2::LEFT_CENTER,
        format!("{}.", index),
        FontId::proportional(12.5),
        TEXT_FAINT,
    );
    ui.painter().text(
        Pos2::new(text_x, rect.center().y - 10.0),
        Align2::LEFT_CENTER,
        truncate(&track.title, (rect.right() - text_x - 170.0).max(40.0) / 7.5),
        FontId::proportional(15.0),
        if is_current { ACCENT } else { TEXT },
    );
    ui.painter().text(
        Pos2::new(text_x, rect.center().y + 10.0),
        Align2::LEFT_CENTER,
        truncate(
            &format!("{} • {}", track.artist, track.album),
            (rect.right() - text_x - 170.0).max(40.0) / 6.0,
        ),
        FontId::proportional(12.5),
        TEXT_MUTED,
    );

    // Duration.
    ui.painter().text(
        Pos2::new(rect.right() - 16.0, rect.center().y),
        Align2::RIGHT_CENTER,
        track.duration_label(),
        FontId::proportional(13.0),
        TEXT_MUTED,
    );
    // Heart toggle.
    let is_fav = favorites.contains(&track.id);
    let heart_center = Pos2::new(rect.right() - 64.0, rect.center().y);
    let heart_rect = Rect::from_center_size(heart_center, Vec2::splat(28.0));
    let heart_resp = ui.interact(
        heart_rect,
        Id::new("heart").with(track.id),
        Sense::click(),
    );
    ui.painter().text(
        heart_center,
        Align2::CENTER_CENTER,
        if is_fav { "♥" } else { "♡" },
        FontId::proportional(17.0),
        if is_fav { ACCENT } else { TEXT_MUTED },
    );
    if heart_resp.clicked() {
        return RowAction::ToggleFavorite(track.id);
    }
    if response.clicked() {
        return RowAction::Play(track.id);
    }
    RowAction::None
}

/// Sidebar library card with a colorful square badge.
fn sidebar_playlist_card(ui: &mut Ui, playlist: &Playlist) -> bool {
    let height = 56.0;
    let width = ui.available_width();
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, height), Sense::click());
    let hovered = response.hovered();
    if hovered {
        ui.painter()
            .add(Shape::rect_filled(rect, egui::CornerRadius::same(6), CARD_HOVER));
    }
    let badge = Rect::from_min_size(
        Pos2::new(rect.left() + 8.0, rect.center().y - 21.0),
        Vec2::splat(42.0),
    );
    album_badge(ui.painter(), badge, &playlist.name);
    ui.painter().text(
        Pos2::new(badge.right() + 10.0, rect.center().y - 10.0),
        Align2::LEFT_CENTER,
        truncate(&playlist.name, (rect.right() - badge.right() - 12.0) / 7.0),
        FontId::proportional(14.0),
        TEXT,
    );
    ui.painter().text(
        Pos2::new(badge.right() + 10.0, rect.center().y + 10.0),
        Align2::LEFT_CENTER,
        format!("Playlist • {} tracks", playlist.track_ids.len()),
        FontId::proportional(12.0),
        TEXT_FAINT,
    );
    response.clicked()
}

/// Playlists page grid card.
fn playlist_grid_card(
    ui: &mut Ui,
    playlist: &Playlist,
    previews: &[String],
    width: f32,
) -> Option<u32> {
    let height = 86.0 + previews.len() as f32 * 22.0;
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, height), Sense::click());
    let hovered = response.hovered();
    ui.painter().add(Shape::rect_filled(
        rect,
        egui::CornerRadius::same(8),
        if hovered { CARD_HOVER } else { CARD_BG },
    ));
    let badge = Rect::from_min_size(rect.left_top() + Vec2::new(14.0, 14.0), Vec2::splat(64.0));
    album_badge(ui.painter(), badge, &playlist.name);
    ui.painter().text(
        Pos2::new(badge.right() + 12.0, badge.center().y - 12.0),
        Align2::LEFT_CENTER,
        truncate(&playlist.name, (rect.right() - badge.right() - 16.0) / 8.0),
        FontId::proportional(16.0),
        TEXT,
    );
    ui.painter().text(
        Pos2::new(badge.right() + 12.0, badge.center().y + 12.0),
        Align2::LEFT_CENTER,
        format!("Playlist • {} tracks", playlist.track_ids.len()),
        FontId::proportional(12.5),
        TEXT_MUTED,
    );
    let mut y = badge.bottom() + 12.0;
    for preview in previews {
        ui.painter().text(
            Pos2::new(rect.left() + 14.0, y),
            Align2::LEFT_TOP,
            preview,
            FontId::proportional(13.0),
            TEXT_MUTED,
        );
        y += 22.0;
    }
    response.clicked().then(|| playlist.track_ids.first().copied()).flatten()
}

/// Sources page row.
fn source_row(ui: &mut Ui, source: &Source) {
    let height = 56.0;
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    let badge = Rect::from_min_size(
        Pos2::new(rect.left() + 8.0, rect.center().y - 24.0),
        Vec2::splat(48.0),
    );
    album_badge(ui.painter(), badge, &source.name);
    ui.painter().text(
        Pos2::new(badge.right() + 14.0, rect.center().y - 10.0),
        Align2::LEFT_CENTER,
        &source.name,
        FontId::proportional(15.0),
        TEXT,
    );
    ui.painter().text(
        Pos2::new(badge.right() + 14.0, rect.center().y + 10.0),
        Align2::LEFT_CENTER,
        format!(
            "{} • {} • {} tracks",
            source.kind_label(),
            source.path,
            source.track_count
        ),
        FontId::proportional(12.5),
        TEXT_MUTED,
    );
}
