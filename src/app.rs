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
use crate::library::{Library, Playlist, Track};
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
    Liked,
    /// Synthetic page shown while the top search box has text.
    Search,
}

pub struct PlayerApp {
    page: Page,
    library: Library,
    sources: Vec<Source>,
    /// Synced lyrics for the current track, loaded on play.
    current_lyrics: crate::lyrics::Lyrics,
    /// Cache of online-fetched lyrics keyed by track id.
    online_lyrics: crate::lyrics::OnlineLyricsCache,
    /// Results arriving from background LRCLIB fetch threads.
    lyrics_rx: std::sync::mpsc::Receiver<(u32, crate::lyrics::LyricsFetch)>,
    lyrics_tx: std::sync::mpsc::Sender<(u32, crate::lyrics::LyricsFetch)>,
    /// UI context, captured on the first frame for repaint wakeups from
    /// background threads.
    egui_ctx: Option<egui::Context>,
    player: AudioPlayer,
    current_track_id: Option<u32>,
    /// Active play queue: playlist track ids when playing from a playlist,
    /// empty when using the whole filtered library.
    queue: Vec<u32>,
    show_lyrics: bool,
    favorites: std::collections::HashSet<u32>,
    /// Volume level remembered when muting, restored on unmute.
    pre_mute_volume: f32,
    search_text: String,
    shuffle: bool,
    repeat: bool,
    /// Wall-clock time of the last periodic folder rescan.
    last_rescan: Option<std::time::Instant>,
    /// Which source rows are expanded in the Sources view.
    expanded_sources: std::collections::HashSet<usize>,
    /// Playlist pending delete confirmation, if any.
    confirm_delete_playlist: Option<String>,
    /// Open "Add Tracks" picker for this playlist name, if any.
    add_tracks_playlist: Option<String>,
    /// Live search text inside the add-tracks picker.
    add_tracks_search: String,
}

impl Default for PlayerApp {
    fn default() -> Self {
        let (lyrics_tx, lyrics_rx) = std::sync::mpsc::channel();
        Self {
            page: Page::Home,
            library: Library::placeholder(),
            sources: placeholder_sources(),
            current_lyrics: crate::lyrics::Lyrics::None,
            online_lyrics: crate::lyrics::OnlineLyricsCache::default(),
            lyrics_rx,
            lyrics_tx,
            egui_ctx: None,
            player: AudioPlayer::default(),
            current_track_id: None,
            queue: Vec::new(),
            show_lyrics: true,
            favorites: std::collections::HashSet::new(),
            pre_mute_volume: 0.8,
            search_text: String::new(),
            shuffle: false,
            repeat: false,
            last_rescan: None,
            expanded_sources: std::collections::HashSet::new(),
            confirm_delete_playlist: None,
            add_tracks_playlist: None,
            add_tracks_search: String::new(),
        }
    }
}

impl PlayerApp {
    pub fn new() -> Self {
        let mut app = Self::default();
        app.restore_state();
        app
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
        // Crisp white blinking caret for text inputs (search bar etc.).
        style.visuals.text_cursor.stroke = Stroke::new(1.5_f32, Color32::WHITE);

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

    /// Assign each custom playlist a color from the badge palette on creation.
    fn next_playlist_color(&self) -> String {
        let idx = self.library.playlists.len() % 6;
        let (r, g, b) = match idx {
            0 => (80, 155, 245),
            1 => (235, 90, 120),
            2 => (250, 190, 60),
            3 => (120, 200, 130),
            4 => (180, 120, 235),
            _ => (90, 200, 220),
        };
        format!("#{r:02X}{g:02X}{b:02X}")
    }

    /// Collect everything worth persisting into a `PersistedState`.
    fn build_state(&self) -> crate::persist::PersistedState {
        let folders = self
            .sources
            .iter()
            .filter_map(|s| s.folder.as_ref())
            .map(|f| f.display().to_string())
            .collect();
        let liked_keys: Vec<String> = self
            .favorites
            .iter()
            .filter_map(|id| self.library.track(*id).map(|t| t.stable_key()))
            .collect();
        let lyrics = self
            .online_lyrics
            .entries()
            .filter_map(|(key, lyrics)| match lyrics {
                crate::lyrics::Lyrics::Synced(_) => Some(crate::persist::CachedLyrics {
                    key: key.to_owned(),
                    lyrics: lyrics.clone(),
                }),
                _ => None,
            })
            .collect();
        crate::persist::PersistedState {
            folders,
            playlists: self.library.playlists.clone(),
            liked_keys,
            volume: self.player.volume,
            muted: self.player.muted,
            lyrics,
        }
    }

    /// Write the current state to disk (called after every relevant change).
    fn save_state(&self) {
        crate::persist::save_state(&self.build_state());
    }

    /// Restore persisted state: playlists, likes, volume, cached lyrics, and
    /// registered folders (scanned immediately so tracks exist on frame one).
    fn restore_state(&mut self) {
        let Some(saved) = crate::persist::load_state() else {
            return;
        };
        self.library.playlists = saved.playlists;
        self.player.volume = saved.volume.clamp(0.0, 1.0);
        self.player.muted = saved.muted;
        self.pre_mute_volume = self.player.volume;
        if let Some(player) = self.player.live_player_pub() {
            player.set_volume(if self.player.muted {
                0.0
            } else {
                self.player.volume
            });
        }
        for entry in saved.lyrics {
            self.online_lyrics.insert_key(entry.key, entry.lyrics);
        }
        // Scan saved folders first so local tracks exist before liked keys
        // and playlist keys are resolved against them.
        for folder in &saved.folders {
            let path = std::path::PathBuf::from(folder);
            if path.is_dir() {
                self.add_or_rescan_folder(path);
            }
        }
        for key in &saved.liked_keys {
            if let Some(track) = self.library.track_by_key(key) {
                self.favorites.insert(track.id);
            }
        }
    }

    fn current_track(&self) -> Option<&Track> {
        self.current_track_id.and_then(|id| self.library.track(id))
    }

    fn play_track(&mut self, id: u32) {
        if let Some(track) = self.library.track(id).cloned() {
            let duration = std::time::Duration::from_secs(u64::from(track.duration_secs));
            let path = track.path.clone();
            // Load synced lyrics (sibling .lrc or embedded tags) for real
            // files, falling back to the online cache.
            self.current_lyrics = match &path {
                Some(p) => crate::lyrics::load_for(p),
                None => crate::lyrics::Lyrics::None,
            };
            let needs_online = matches!(self.current_lyrics, crate::lyrics::Lyrics::None);
            if needs_online {
                let stable_key = track.stable_key();
                if let Some(cached) = self.online_lyrics.get(id).or_else(|| self.online_lyrics.get_key(&stable_key)) {
                    self.current_lyrics = cached.clone();
                } else {
                    // Mark as in-flight and spawn a background LRCLIB fetch.
                    self.current_lyrics = crate::lyrics::Lyrics::Searching;
                    self.spawn_online_lyrics_fetch(&track);
                }
            }
            match &path {
                // Real file on disk: decode and play through rodio.
                Some(p) => {
                    if self.player.play_file(p, duration) {
                        self.current_track_id = Some(id);
                    } else {
                        // Decoding failed: keep UI consistent via simulation.
                        self.current_track_id = Some(id);
                        self.player.play_simulated(duration);
                    }
                }
                // Demo track with no file: simulated playback, no panic.
                None => {
                    self.current_track_id = Some(id);
                    self.player.play_simulated(duration);
                }
            }
        }
    }

    /// Fire a background thread querying LRCLIB for this track's lyrics.
    /// The result arrives through `lyrics_rx`; the thread requests a repaint
    /// on completion so the UI picks it up immediately.
    fn spawn_online_lyrics_fetch(&self, track: &Track) {
        let tx = self.lyrics_tx.clone();
        let ctx = self
            .egui_ctx
            .clone()
            .expect("egui_ctx captured on first update");
        let id = track.id;
        let title = track.title.clone();
        let artist = track.artist.clone();
        let duration = std::time::Duration::from_secs(u64::from(track.duration_secs));
        std::thread::spawn(move || {
            let outcome = crate::lyrics::fetch_online(&title, &artist, duration);
            // Always send a completion message so Searching never hangs.
            let _ = tx.send((id, outcome));
            // Wake the UI thread right away — don't wait for mouse input.
            ctx.request_repaint();
        });
    }

    /// Drain finished background lyrics fetches; if one matches the current
    /// track, cache it and display it live.
    fn poll_online_lyrics(&mut self) {
        let mut changed = false;
        while let Ok((track_id, outcome)) = self.lyrics_rx.try_recv() {
            let is_current = self.current_track_id == Some(track_id);
            match outcome {
                crate::lyrics::LyricsFetch::Found(lines) => {
                    let lyrics = crate::lyrics::Lyrics::Synced(lines);
                    if is_current {
                        self.current_lyrics = lyrics.clone();
                    }
                    self.online_lyrics.insert(track_id, lyrics.clone());
                    if let Some(key) = self.library.track(track_id).map(|t| t.stable_key()) {
                        self.online_lyrics.insert_key(key, lyrics);
                    }
                    changed = true;
                }
                crate::lyrics::LyricsFetch::NotFound => {
                    if is_current {
                        self.current_lyrics = crate::lyrics::Lyrics::None;
                    }
                    self.online_lyrics.insert(track_id, crate::lyrics::Lyrics::None);
                }
                crate::lyrics::LyricsFetch::Error(err) => {
                    if is_current {
                        self.current_lyrics = crate::lyrics::Lyrics::Error(err.clone());
                    }
                    // Errors are not cached: the next play retries, in case
                    // the network was temporarily down.
                }
            }
        }
        if changed {
            self.save_state();
        }
    }

    // --- Source management ---

    /// Add or rescan a folder source. Existing paths are rescanned in-place
    /// (no duplicate rows); new folders get a fresh source id.
    fn add_or_rescan_folder(&mut self, folder: std::path::PathBuf) {
        let existing = self
            .sources
            .iter()
            .position(|s| s.folder.as_deref() == Some(folder.as_path()));
        let scan = crate::sources::scan_folder(&folder);
        let count = scan.len() as u32;
        match existing {
            Some(idx) => {
                let source_id = self.sources[idx].id;
                self.library.replace_source_tracks(source_id, scan);
                self.sources[idx].track_count = count;
            }
            None => {
                // Source ids are stable indices; the demo source is 0 and
                // user folders take successive slot numbers.
                let source_id = self.next_source_id();
                let folder_name = folder
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("Music")
                    .to_owned();
                let mut scan = scan;
                // Deterministic path-hashed ids survive rescans.
                for track in scan.iter_mut() {
                    track.id = Track::stable_id(track.path.as_deref(), &track.title);
                    track.source_id = source_id;
                }
                self.library.extend_tracks(scan);
                self.sources.push(Source {
                    id: source_id,
                    name: folder_name,
                    kind: crate::sources::SourceKind::LocalFolder,
                    path: folder.display().to_string(),
                    folder: Some(folder),
                    track_count: count,
                });
                self.save_state();
            }
        }
    }

    /// Fresh source id: max existing id + 1 (ids persist when sources are
    /// deleted, so removals never renumber other sources' tracks).
    fn next_source_id(&self) -> usize {
        self.sources.iter().map(|s| s.id).max().unwrap_or(0) + 1
    }

    /// Rescan a source by id. Demo sources (no folder) are a no-op.
    fn rescan_source(&mut self, source_id: usize) {
        let Some(folder) = self
            .sources
            .iter()
            .find(|s| s.id == source_id)
            .and_then(|s| s.folder.clone())
        else {
            return;
        };
        self.add_or_rescan_folder(folder);
    }

    /// Remove a source and all of its tracks; stops playback if the current
    /// track belonged to it.
    fn remove_source(&mut self, source_id: usize) {
        let current_removed = self
            .current_track_id
            .and_then(|id| self.library.track(id))
            .map(|t| t.source_id == source_id)
            .unwrap_or(false);
        self.library.remove_source_tracks(source_id);
        self.sources.retain(|s| s.id != source_id);
        if current_removed {
            self.player.stop();
            self.current_track_id = None;
            self.current_lyrics = crate::lyrics::Lyrics::None;
        }
        self.save_state();
    }

    /// Remove a single track; stops playback if it was current.
    fn remove_track(&mut self, id: u32) {
        if self.current_track_id == Some(id) {
            self.player.stop();
            self.current_track_id = None;
            self.current_lyrics = crate::lyrics::Lyrics::None;
        }
        self.favorites.remove(&id);
        self.library.remove_track(id);
        // Update the owning source's count.
        if let Some(source_id) = self
            .sources
            .iter()
            .find(|s| s.track_count > 0)
            .map(|s| s.id)
        {
            let _ = source_id;
        }
        let counts = self.source_track_counts();
        for source in &mut self.sources {
            if let Some(c) = counts.get(&source.id) {
                source.track_count = *c;
            }
        }
        self.save_state();
    }

    /// Live per-source track counts from the library.
    fn source_track_counts(&self) -> std::collections::HashMap<usize, u32> {
        let mut counts = std::collections::HashMap::new();
        for track in &self.library.tracks {
            *counts.entry(track.source_id).or_insert(0u32) += 1;
        }
        counts
    }

    /// Periodic rescan of all registered folders (every 3 seconds).
    fn periodic_rescan(&mut self) {
        let folders: Vec<std::path::PathBuf> = self
            .sources
            .iter()
            .filter_map(|s| s.folder.clone())
            .collect();
        for folder in folders {
            self.add_or_rescan_folder(folder);
        }
        // Keep counts honest even without folders.
        let counts = self.source_track_counts();
        for source in &mut self.sources {
            if let Some(c) = counts.get(&source.id) {
                source.track_count = *c;
            }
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

    /// The active play queue: when set, auto-advance and skip navigate
    /// within this list (e.g. a playlist); otherwise the filtered library.
    fn queue_ids(&self) -> Vec<u32> {
        if self.queue.is_empty() {
            self.filtered_tracks().iter().map(|t| t.id).collect()
        } else {
            self.queue.clone()
        }
    }

    /// Load a queue and start playing from a specific track in it.
    fn play_from_queue(&mut self, queue: Vec<u32>, start: u32) {
        self.queue = queue;
        self.play_track(start);
    }

    fn skip_next(&mut self) {
        let ids = self.queue_ids();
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
        if self.player.position().as_secs() > 3 {
            self.player.seek(0.0);
            return;
        }
        let ids = self.queue_ids();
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
    // ("Neon Corridor" -> "NC", "Rust & Rainfall" -> "RR", "“Golden”" -> "GO").
    let initials: String = {
        // Strip surrounding/leading punctuation and quotes from each word,
        // then drop words left empty (connectors like "&" or "—").
        let words: Vec<String> = seed_text
            .split_whitespace()
            .map(|w| {
                w.trim_start_matches(|c: char| !c.is_alphanumeric())
                    .trim_end_matches(|c: char| !c.is_alphanumeric())
                    .to_owned()
            })
            .filter(|w| !w.is_empty())
            .collect();
        let first_letters: Vec<char> = words
            .iter()
            .filter_map(|w| w.chars().next())
            .take(2)
            .collect();
        if first_letters.is_empty() {
            // No alphanumeric characters at all: fall back to the first
            // two characters of the raw text.
            seed_text.chars().take(2).collect::<String>().to_uppercase()
        } else {
            first_letters.into_iter().collect::<String>().to_uppercase()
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

/// Parse a persisted `#RRGGBB` playlist color, falling back to the accent.
fn playlist_color(playlist: &Playlist) -> Color32 {
    let hex = playlist.color.trim_start_matches('#');
    if hex.len() == 6 {
        if let (Ok(r), Ok(g), Ok(b)) = (
            u8::from_str_radix(&hex[0..2], 16),
            u8::from_str_radix(&hex[2..4], 16),
            u8::from_str_radix(&hex[4..6], 16),
        ) {
            return Color32::from_rgb(r, g, b);
        }
    }
    ACCENT
}

/// 28x28 circular "add playlist" button: #242424 fill, #333333 hover,
/// bold 18px white `+` glyph.
fn add_playlist_button(ui: &mut Ui) -> bool {
    let size = 28.0;
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(size), Sense::click());
    let hovered = response.hovered();
    ui.painter().add(Shape::rect_filled(
        rect,
        egui::CornerRadius::same(14),
        if hovered {
            Color32::from_rgb(51, 51, 51) // #333333
        } else {
            Color32::from_rgb(36, 36, 36) // #242424
        },
    ));
    // Crisp painted plus: two centered bars.
    let c = rect.center();
    let arm = 9.0;
    let thickness = 2.2;
    let color = Color32::WHITE;
    ui.painter().add(Shape::rect_filled(
        Rect::from_center_size(c, Vec2::new(arm * 2.0, thickness)),
        egui::CornerRadius::same(1),
        color,
    ));
    ui.painter().add(Shape::rect_filled(
        Rect::from_center_size(c, Vec2::new(thickness, arm * 2.0)),
        egui::CornerRadius::same(1),
        color,
    ));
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
    // Slightly taller rows and larger type than the playlist cards so the
    // primary navigation reads clearly.
    let height = 44.0;
    let font = FontId::proportional(16.0);
    let icon_font = FontId::proportional(17.0);
    let (rect, response) =
        ui.allocate_exact_size(Vec2::new(ui.available_width(), height), Sense::click());
    let hovered = response.hovered();
    if selected {
        let indicator = Rect::from_min_max(
            Pos2::new(rect.left(), rect.top() + 10.0),
            Pos2::new(rect.left() + 3.0, rect.bottom() - 10.0),
        );
        ui.painter().add(Shape::rect_filled(indicator, egui::CornerRadius::same(2), ACCENT));
    }
    let icon_galley = ui.painter().layout_no_wrap(
        icon.to_owned(),
        icon_font.clone(),
        if selected || hovered { TEXT } else { TEXT_MUTED },
    );
    ui.painter().galley(
        Pos2::new(rect.left() + 16.0, rect.center().y - icon_galley.size().y / 2.0),
        icon_galley,
        if selected || hovered { TEXT } else { TEXT_MUTED },
    );
    ui.painter().text(
        Pos2::new(rect.left() + 44.0, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        font,
        if selected || hovered { TEXT } else { TEXT_MUTED },
    );
    response.clicked()
}

/// Search pill with magnifier icon, a real `egui::TextEdit` (so the blinking
/// white caret works), click-anywhere focus, focus highlight + border, and a
/// clear `×` button on the right whenever the query is non-empty.
fn search_pill(ui: &mut Ui, search_text: &mut String) {
    let width = 360.0_f32.min(ui.available_width() * 0.75);
    let height = 38.0;
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    let edit_id = Id::new("top-search");
    let focused = ui.memory(|m| m.has_focus(edit_id));
    // Focused pills lighten (#2A2A2A) and gain a subtle border; typed queries
    // keep the card background; idle pills stay dark (#1A1A1A).
    let (bg, border) = if focused {
        (
            Color32::from_rgb(42, 42, 42),   // #2A2A2A
            Stroke::new(1.0_f32, Color32::from_rgb(85, 85, 85)), // #555555
        )
    } else if !search_text.is_empty() {
        (CARD_BG, Stroke::NONE)
    } else {
        (Color32::from_rgb(26, 26, 26), Stroke::NONE) // #1A1A1A
    };
    ui.painter().add(Shape::rect_filled(
        rect,
        egui::CornerRadius::same((height / 2.0) as u8),
        bg,
    ));
    if border != Stroke::NONE {
        ui.painter().add(Shape::rect_stroke(
            rect,
            egui::CornerRadius::same((height / 2.0) as u8),
            border,
            egui::StrokeKind::Inside,
        ));
    }
    ui.painter().text(
        Pos2::new(rect.left() + 16.0, rect.center().y),
        Align2::LEFT_CENTER,
        "🔍",
        FontId::proportional(15.0),
        if focused { TEXT } else { TEXT_MUTED },
    );

    // The inner TextEdit occupies the pill body; clicking anywhere in the
    // pill (padding included) requests focus on it immediately.
    let edit_rect = Rect::from_min_max(
        Pos2::new(rect.left() + 40.0, rect.top() + 5.0),
        Pos2::new(rect.right() - 36.0, rect.bottom() - 5.0),
    );
    ui.scope_builder(egui::UiBuilder::new().max_rect(edit_rect), |ui| {
        let edit = egui::TextEdit::singleline(search_text)
            .id(edit_id)
            .frame(false)
            .hint_text("What do you want to play?")
            .desired_width(edit_rect.width())
            .font(FontId::proportional(14.0));
        ui.add(edit);
    });
    let pill_resp = ui
        .interact(rect, Id::new("search-pill-hit"), Sense::click())
        .on_hover_cursor(egui::CursorIcon::Text);
    if pill_resp.clicked() {
        ui.memory_mut(|m| m.request_focus(edit_id));
    }
    // Escape leaves the search field.
    if focused && ui.input(|i| i.key_pressed(Key::Escape)) {
        ui.memory_mut(|m| m.surrender_focus(edit_id));
    }

    // Clear button inside the right edge of the pill (only with a query).
    if !search_text.is_empty() {
        let clear_center = Pos2::new(rect.right() - 18.0, rect.center().y);
        let clear_rect = Rect::from_center_size(clear_center, Vec2::splat(24.0));
        let clear_resp = ui
            .interact(clear_rect, Id::new("search-clear"), Sense::click())
            .on_hover_text("Clear search");
        paint_x(
            ui,
            clear_center,
            5.0,
            if clear_resp.hovered() { TEXT } else { TEXT_MUTED },
        );
        if clear_resp.clicked() {
            search_text.clear();
            ui.memory_mut(|m| m.surrender_focus(edit_id));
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
        // Capture the context for background-thread repaint wakeups.
        if self.egui_ctx.is_none() {
            self.egui_ctx = Some(ctx.clone());
        }
        // Auto-advance when the current track finishes.
        if self.player.tick() {
            self.skip_next();
        }

        // Pick up finished background LRCLIB fetches.
        self.poll_online_lyrics();

        // Periodic background rescan of registered folders (every 3s).
        let rescan_due = self
            .last_rescan
            .map(|t| t.elapsed() >= std::time::Duration::from_secs(3))
            .unwrap_or(true);
        if rescan_due {
            self.periodic_rescan();
            self.last_rescan = Some(std::time::Instant::now());
            // Keep rescanning on a timer even when idle.
            ctx.request_repaint_after(std::time::Duration::from_secs(3));
        }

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

        // Keep the UI repainting while audio plays so the seek bar moves.
        if self.player.transport == Transport::Playing {
            ctx.request_repaint();
        }

        // Live search: a non-empty query forces the Search Results view
        // (unless a modal is open on top). Clearing it returns to the page.
        if self.add_tracks_playlist.is_none() && self.confirm_delete_playlist.is_none() {
            if self.search_text.trim().is_empty() {
                if self.page == Page::Search {
                    self.page = Page::Home;
                }
            } else {
                self.page = Page::Search;
            }
        }

        self.draw_bottom_bar(ctx);
        if self.show_lyrics {
            self.draw_lyrics_panel(ctx);
        }
        self.draw_sidebar(ctx);
        self.draw_main(ctx);
        self.draw_playlist_delete_modal(ctx);
        self.draw_add_tracks_modal(ctx);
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
                            Page::Liked => self.liked_page(ui),
                            Page::Search => self.search_page(ui),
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
                        self.search_text.clear();
                        self.page = page;
                    }
                }
                // Liked Songs pinned collection, styled like a nav row but
                // kept above "Your Library" per the Spotify layout.
                if sidebar_item(ui, "♥", "Liked Songs", self.page == Page::Liked) {
                    self.search_text.clear();
                    self.page = Page::Liked;
                }
                ui.add_space(16.0);
                hline(ui);
                ui.add_space(16.0);

                // --- Your Library ---
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Your Library").color(TEXT).strong().size(15.0));
                    ui.with_layout(Layout::right_to_left(egui::Align::Center), |ui| {
                        if add_playlist_button(ui) {
                            let name = format!("New Playlist {}", self.library.playlists.len() + 1);
                            let color = self.next_playlist_color();
                            self.library.playlists.push(Playlist {
                                name,
                                color,
                                track_keys: vec![],
                            });
                            self.save_state();
                        }
                    });
                });
                ui.add_space(8.0);

                for i in 0..self.library.playlists.len() {
                    let playlist = self.library.playlists[i].clone();
                    let mut delete_requested = false;
                    if sidebar_playlist_card(ui, &playlist, &mut delete_requested) {
                        self.search_text.clear();
                        self.page = Page::Playlists;
                    }
                    if delete_requested {
                        self.confirm_delete_playlist = Some(playlist.name.clone());
                    }
                    ui.add_space(4.0);
                }
            });
    }

    /// Centered modal asking the user to confirm a playlist deletion.
    /// Returns `true` while open (blocks input behind it).
    fn draw_playlist_delete_modal(&mut self, ctx: &egui::Context) {
        let Some(name) = self.confirm_delete_playlist.clone() else {
            return;
        };
        egui::Area::new(Id::new("playlist-delete-modal"))
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .order(egui::Order::Foreground)
            .interactable(true)
            .show(ctx, |ui| {
                let frame = egui::Frame::new()
                    .fill(CARD_BG)
                    .corner_radius(10.0)
                    .inner_margin(egui::Margin::symmetric(24, 20))
                    .shadow(egui::Shadow {
                        blur: 24,
                        offset: [0, 8],
                        color: Color32::from_black_alpha(160),
                        ..Default::default()
                    });
                frame.show(ui, |ui| {
                    ui.set_min_width(320.0);
                    ui.label(
                        RichText::new("Delete playlist")
                            .size(18.0)
                            .strong()
                            .color(TEXT),
                    );
                    ui.add_space(10.0);
                    ui.label(
                        RichText::new(format!("Are you sure you want to delete '{name}'?"))
                            .color(TEXT_MUTED),
                    );
                    ui.add_space(18.0);
                    ui.horizontal(|ui| {
                        // Muted neutral Yes button (performs the deletion).
                        let yes_w = 96.0;
                        let (yes_rect, yes_resp) =
                            ui.allocate_exact_size(Vec2::new(yes_w, 34.0), Sense::click());
                        let yes_hover = yes_resp.hovered();
                        ui.painter().add(Shape::rect_filled(
                            yes_rect,
                            egui::CornerRadius::same(17),
                            if yes_hover { CARD_HOVER } else { CARD_BG },
                        ));
                        ui.painter().text(
                            yes_rect.center(),
                            Align2::CENTER_CENTER,
                            "Yes",
                            FontId::proportional(14.0),
                            if yes_hover { TEXT } else { TEXT_MUTED },
                        );
                        if yes_resp.clicked() {
                            self.library
                                .playlists
                                .retain(|p| p.name != name);
                            self.confirm_delete_playlist = None;
                            self.save_state();
                        }
                        ui.add_space(10.0);
                        // Prominent red No button (prevents accidental deletes).
                        let (no_rect, no_resp) =
                            ui.allocate_exact_size(Vec2::new(96.0, 34.0), Sense::click());
                        ui.painter().add(Shape::rect_filled(
                            no_rect,
                            egui::CornerRadius::same(17),
                            Color32::from_rgb(229, 57, 53), // #E53935
                        ));
                        ui.painter().text(
                            no_rect.center(),
                            Align2::CENTER_CENTER,
                            "No",
                            FontId::proportional(14.0),
                            Color32::WHITE,
                        );
                        if no_resp.clicked() {
                            self.confirm_delete_playlist = None;
                        }
                    });
                });
            });
        // Dim modal: repaint while open.
        ctx.request_repaint();
    }

    /// Centered "Add Tracks to [Playlist]" picker modal with a live search
    /// box, "+ Add" buttons per track, and "Added" checkmarks.
    fn draw_add_tracks_modal(&mut self, ctx: &egui::Context) {
        let Some(playlist_name) = self.add_tracks_playlist.clone() else {
            return;
        };
        let playlist_tracks: Vec<String> = self
            .library
            .playlists
            .iter()
            .find(|p| p.name == playlist_name)
            .map(|p| p.track_keys.clone())
            .unwrap_or_default();
        let query = self.add_tracks_search.trim().to_lowercase();
        let matches: Vec<Track> = self
            .library
            .tracks
            .iter()
            .filter(|t| {
                query.is_empty()
                    || t.title.to_lowercase().contains(&query)
                    || t.artist.to_lowercase().contains(&query)
            })
            .cloned()
            .collect();
        egui::Area::new(Id::new("add-tracks-modal"))
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .order(egui::Order::Foreground)
            .interactable(true)
            .show(ctx, |ui| {
                let frame = egui::Frame::new()
                    .fill(CARD_BG)
                    .corner_radius(10.0)
                    .inner_margin(egui::Margin::symmetric(24, 20))
                    .shadow(egui::Shadow {
                        blur: 24,
                        offset: [0, 8],
                        color: Color32::from_black_alpha(160),
                        ..Default::default()
                    });
                frame.show(ui, |ui| {
                    ui.set_min_width(420.0);
                    ui.set_min_height(60.0);
                    ui.label(
                        RichText::new(format!("Add Tracks to {playlist_name}"))
                            .size(18.0)
                            .strong()
                            .color(TEXT),
                    );
                    ui.add_space(12.0);
                    // Live search box (egui's built-in singleline text edit,
                    // styled dark by our global style).
                    let search = egui::TextEdit::singleline(&mut self.add_tracks_search)
                        .hint_text("Search tracks by title or artist...")
                        .desired_width(ui.available_width() - 90.0);
                    ui.horizontal(|ui| {
                        ui.add(search);
                        // Close button.
                        let (close_rect, close_resp) =
                            ui.allocate_exact_size(Vec2::splat(30.0), Sense::click());
                        let close_center = close_rect.center();
                        let close_resp = close_resp.on_hover_text("Close");
                        let close_color = if close_resp.hovered() {
                            Color32::from_rgb(235, 90, 120)
                        } else {
                            TEXT_MUTED
                        };
                        paint_x(ui, close_center, 7.0, close_color);
                        if close_resp.clicked() {
                            self.add_tracks_playlist = None;
                        }
                    });
                    ui.add_space(10.0);
                    egui::ScrollArea::vertical()
                        .max_height(320.0)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            if matches.is_empty() {
                                ui.label(
                                    RichText::new("No tracks match your search")
                                        .color(TEXT_FAINT),
                                );
                            }
                            for track in &matches {
                                let row_h = 40.0;
                                let (rect, _) =
                                    ui.allocate_exact_size(Vec2::new(ui.available_width(), row_h), Sense::hover());
                                if rect_contains_pointer(ui, rect) {
                                    ui.painter().add(Shape::rect_filled(
                                        rect,
                                        egui::CornerRadius::same(5),
                                        CARD_HOVER,
                                    ));
                                }
                                ui.painter().text(
                                    Pos2::new(rect.left() + 10.0, rect.center().y),
                                    Align2::LEFT_CENTER,
                                    truncate(
                                        &format!("{} — {}", track.title, track.artist),
                                        (rect.width() - 120.0).max(60.0) / 6.3,
                                    ),
                                    FontId::proportional(14.0),
                                    TEXT,
                                );
                                // Right side: "+ Add" pill or "Added" check.
                                let btn_w = 84.0;
                                let btn_rect = Rect::from_min_size(
                                    Pos2::new(rect.right() - btn_w - 8.0, rect.center().y - 14.0),
                                    Vec2::new(btn_w, 28.0),
                                );
                                let already =
                                    playlist_tracks.contains(&track.stable_key());
                                if already {
                                    ui.painter().text(
                                        btn_rect.center(),
                                        Align2::CENTER_CENTER,
                                        "✓ Added",
                                        FontId::proportional(13.0),
                                        ACCENT,
                                    );
                                } else {
                                    let add_resp = ui
                                        .interact(
                                            btn_rect,
                                            Id::new("picker-add").with(track.id),
                                            Sense::click(),
                                        )
                                        .on_hover_text(format!("Add {}", track.title));
                                    let bg = if add_resp.hovered() {
                                        ACCENT_HOVER_BTN
                                    } else {
                                        ACCENT
                                    };
                                    ui.painter().add(Shape::rect_filled(
                                        btn_rect,
                                        egui::CornerRadius::same(14),
                                        bg,
                                    ));
                                    // Painted plus + "Add".
                                    let plus_center = Pos2::new(
                                        btn_rect.left() + 16.0,
                                        btn_rect.center().y,
                                    );
                                    let arm = 3.5;
                                    ui.painter().add(Shape::rect_filled(
                                        Rect::from_center_size(plus_center, Vec2::new(arm * 2.0, 1.6)),
                                        egui::CornerRadius::same(1),
                                        Color32::BLACK,
                                    ));
                                    ui.painter().add(Shape::rect_filled(
                                        Rect::from_center_size(plus_center, Vec2::new(1.6, arm * 2.0)),
                                        egui::CornerRadius::same(1),
                                        Color32::BLACK,
                                    ));
                                    ui.painter().text(
                                        Pos2::new(btn_rect.left() + 26.0, btn_rect.center().y),
                                        Align2::LEFT_CENTER,
                                        "Add",
                                        FontId::proportional(13.0),
                                        Color32::BLACK,
                                    );
                                    if add_resp.clicked() {
                                        if let Some(pl) = self
                                            .library
                                            .playlists
                                            .iter_mut()
                                            .find(|p| p.name == playlist_name)
                                        {
                                            pl.push_key(track.stable_key());
                                        }
                                        self.save_state();
                                    }
                                }
                            }
                        });
                });
            });
        ctx.request_repaint();
    }

    fn draw_lyrics_panel(&mut self, ctx: &egui::Context) {
        let track_title = self.current_track().map(|t| t.title.clone());
        let pos = self.player.position();
        let lyrics = self.current_lyrics.clone();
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
                match lyrics {
                    crate::lyrics::Lyrics::None => {
                        // Clean empty state with a hint for adding .lrc files.
                        ui.label(
                            RichText::new("No synced lyrics found for this track")
                                .color(TEXT_MUTED),
                        );
                        ui.add_space(8.0);
                        ui.label(
                            RichText::new(
                                "Place a matching .lrc file next to the audio file to see lyrics here.",
                            )
                            .small()
                            .color(TEXT_FAINT),
                        );
                    }
                    crate::lyrics::Lyrics::Searching => {
                        ui.label(
                            RichText::new("Searching online lyrics...")
                                .color(TEXT_MUTED),
                        );
                    }
                    crate::lyrics::Lyrics::Error(err) => {
                        ui.label(RichText::new(err).small().color(TEXT_MUTED));
                        ui.add_space(8.0);
                        ui.label(
                            RichText::new(
                                "You can retry by replaying the track.",
                            )
                            .small()
                            .color(TEXT_FAINT),
                        );
                    }
                    crate::lyrics::Lyrics::Synced(lines) => {
                        let active_idx = crate::lyrics::active_line_index(&lines, pos);
                        egui::ScrollArea::vertical()
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                for (i, line) in lines.iter().enumerate() {
                                    let is_active = Some(i) == active_idx;
                                    let label = if is_active {
                                        ui.label(
                                            RichText::new(&line.text)
                                                .size(18.0)
                                                .strong()
                                                .color(TEXT),
                                        )
                                    } else if active_idx.is_some_and(|a| i < a) {
                                        ui.label(
                                            RichText::new(&line.text)
                                                .size(15.0)
                                                .color(TEXT_MUTED),
                                        )
                                    } else {
                                        ui.label(
                                            RichText::new(&line.text)
                                                .size(15.0)
                                                .color(TEXT_FAINT),
                                        )
                                    };
                                    // Auto-scroll the active line into view.
                                    if is_active {
                                        ui.scroll_to_rect(
                                            label.rect,
                                            Some(egui::Align::Center),
                                        );
                                    }
                                    ui.add_space(6.0);
                                }
                            });
                    }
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
        let cur_time = format_duration(self.player.position());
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
                                self.save_state();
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
                    // Speaker icon: click to toggle mute, remembering the
                    // pre-mute level; shows a muted speaker at zero volume.
                    let spk_center = Pos2::new(vol_rect.left() - 22.0, rrect.center().y);
                    let spk_rect = Rect::from_center_size(spk_center, Vec2::splat(30.0));
                    let spk_resp = ui.interact(spk_rect, Id::new("mute"), Sense::click());
                    let muted_now = self.player.muted || self.player.volume <= 0.0;
                    ui.painter().text(
                        spk_center,
                        Align2::CENTER_CENTER,
                        if muted_now { "🔇" } else { "🔊" },
                        FontId::proportional(19.0),
                        if spk_resp.hovered() { TEXT } else { TEXT_MUTED },
                    );
                    if spk_resp.clicked() {
                        let muted = !self.player.muted;
                        if muted {
                            // Remember the level so unmute restores it.
                            self.pre_mute_volume = self.player.volume.max(0.05);
                        } else {
                            self.player.volume = self.pre_mute_volume;
                        }
                        self.player.set_muted(muted);
                        self.save_state();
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
                        // set_volume clears the muted flag when volume rises.
                        self.player.set_volume(f);
                        self.save_state();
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
        for track in &tracks {
            match track_row(ui, track, self.current_track_id == Some(track.id), &favorites) {
                RowAction::Play(id) => self.play_track(id),
                RowAction::ToggleFavorite(id) => {
                    if self.favorites.contains(&id) {
                        self.favorites.remove(&id);
                    } else {
                        self.favorites.insert(id);
                    }
                    self.save_state();
                }
                RowAction::Remove(id) => self.remove_track(id),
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
            let tracks: Vec<Track> = playlist.resolve(&self.library).into_iter().cloned().collect();
            let mut card_action = PlaylistCardAction::None;
            playlist_grid_card(
                ui,
                &playlist,
                &tracks,
                self.current_track_id,
                card_w,
                &mut card_action,
            );
            match card_action {
                PlaylistCardAction::None => {}
                PlaylistCardAction::PlayTrack(track) => {
                    // Play this track now, with the playlist (in key order)
                    // as the persistent queue.
                    let queue: Vec<u32> = playlist
                        .resolve(&self.library)
                        .into_iter()
                        .map(|t| t.id)
                        .collect();
                    self.play_from_queue(queue, track.id);
                }
                PlaylistCardAction::PlayPlaylist => {
                    // Play the whole playlist from its first track.
                    let resolved = playlist.resolve(&self.library);
                    if let Some(first) = resolved.first().cloned() {
                        let queue: Vec<u32> =
                            resolved.into_iter().map(|t| t.id).collect();
                        self.play_from_queue(queue, first.id);
                    }
                }
                PlaylistCardAction::RemoveTrack(track) => {
                    // Remove the stable key — membership stays gone even if
                    // the same track appears elsewhere or is rescanned.
                    for pl in &mut self.library.playlists {
                        if pl.name == playlist.name {
                            pl.remove_key(&track.stable_key());
                        }
                    }
                    self.save_state();
                }
                PlaylistCardAction::DeletePlaylist => {
                    self.confirm_delete_playlist = Some(playlist.name.clone());
                }
                PlaylistCardAction::AddTrack => {
                    // Open the searchable Add Tracks picker for this playlist.
                    self.add_tracks_playlist = Some(playlist.name.clone());
                    self.add_tracks_search.clear();
                }
            }
            ui.add_space(6.0);
        }
    }

    /// Search Results view: matching tracks (click to play) and playlists.
    fn search_page(&mut self, ui: &mut Ui) {
        let query = self.search_text.trim().to_lowercase();
        ui.label(RichText::new("Search Results").size(26.0).strong().color(TEXT));
        ui.add_space(4.0);
        ui.label(
            RichText::new(format!("Showing results for \"{}\"", self.search_text.trim()))
                .color(TEXT_MUTED),
        );
        ui.add_space(14.0);

        // Matching playlists.
        let matching_playlists: Vec<Playlist> = self
            .library
            .playlists
            .iter()
            .filter(|p| p.name.to_lowercase().contains(&query))
            .cloned()
            .collect();
        if !matching_playlists.is_empty() {
            ui.label(RichText::new("Playlists").strong().color(TEXT));
            ui.add_space(6.0);
            let card_w = (ui.available_width() - 12.0).min(360.0).max(220.0);
            for playlist in &matching_playlists {
                let resolved: Vec<Track> =
                    playlist.resolve(&self.library).into_iter().cloned().collect();
                let mut action = PlaylistCardAction::None;
                playlist_grid_card(ui, playlist, &resolved, self.current_track_id, card_w, &mut action);
                match action {
                    PlaylistCardAction::None => {}
                    PlaylistCardAction::PlayTrack(track) => {
                        let queue: Vec<u32> = playlist
                            .resolve(&self.library)
                            .into_iter()
                            .map(|t| t.id)
                            .collect();
                        self.play_from_queue(queue, track.id);
                    }
                    PlaylistCardAction::PlayPlaylist => {
                        let resolved = playlist.resolve(&self.library);
                        if let Some(first) = resolved.first().cloned() {
                            let queue: Vec<u32> = resolved.into_iter().map(|t| t.id).collect();
                            self.play_from_queue(queue, first.id);
                        }
                    }
                    PlaylistCardAction::RemoveTrack(track) => {
                        for pl in &mut self.library.playlists {
                            if pl.name == playlist.name {
                                pl.remove_key(&track.stable_key());
                            }
                        }
                        self.save_state();
                    }
                    PlaylistCardAction::DeletePlaylist => {
                        self.confirm_delete_playlist = Some(playlist.name.clone());
                    }
                    PlaylistCardAction::AddTrack => {
                        self.add_tracks_playlist = Some(playlist.name.clone());
                        self.add_tracks_search.clear();
                    }
                }
                ui.add_space(6.0);
            }
            ui.add_space(10.0);
        }

        // Matching tracks.
        ui.label(RichText::new("Tracks").strong().color(TEXT));
        ui.add_space(6.0);
        let tracks = self.filtered_tracks();
        if tracks.is_empty() && matching_playlists.is_empty() {
            ui.label(
                RichText::new("No tracks or playlists match your search")
                    .color(TEXT_FAINT),
            );
            return;
        }
        let favorites = self.favorites.clone();
        for track in &tracks {
            match track_row(ui, track, self.current_track_id == Some(track.id), &favorites) {
                RowAction::Play(id) => self.play_track(id),
                RowAction::ToggleFavorite(id) => {
                    if self.favorites.contains(&id) {
                        self.favorites.remove(&id);
                    } else {
                        self.favorites.insert(id);
                    }
                    self.save_state();
                }
                RowAction::Remove(id) => self.remove_track(id),
                RowAction::None => {}
            }
            ui.add_space(2.0);
        }
    }

    /// Liked Songs collection: every track with a filled heart, click to
    /// play, heart toggles persist via the shared favorites path.
    fn liked_page(&mut self, ui: &mut Ui) {
        ui.label(RichText::new("Liked Songs").size(26.0).strong().color(TEXT));
        ui.add_space(4.0);
        let liked: Vec<Track> = self
            .library
            .tracks
            .iter()
            .filter(|t| self.favorites.contains(&t.id))
            .cloned()
            .collect();
        let count = liked.len();
        ui.label(
            RichText::new(format!(
                "{count} liked track{}",
                if count == 1 { "" } else { "s" }
            ))
            .color(TEXT_MUTED),
        );
        ui.add_space(12.0);

        if liked.is_empty() {
            ui.label(
                RichText::new("Songs you like with the ♡ button will show up here")
                    .color(TEXT_FAINT),
            );
            return;
        }
        let favorites = self.favorites.clone();
        for track in &liked {
            match track_row(ui, track, self.current_track_id == Some(track.id), &favorites) {
                RowAction::Play(id) => self.play_track(id),
                RowAction::ToggleFavorite(id) => {
                    if self.favorites.contains(&id) {
                        self.favorites.remove(&id);
                    } else {
                        self.favorites.insert(id);
                    }
                    self.save_state();
                }
                RowAction::Remove(id) => self.remove_track(id),
                RowAction::None => {}
            }
            ui.add_space(2.0);
        }
    }

    fn sources_page(&mut self, ui: &mut Ui) {
        ui.label(RichText::new("Sources").size(26.0).strong().color(TEXT));
        ui.add_space(6.0);
        ui.label(
            RichText::new("Manage your local music folders and library sources")
                .color(TEXT_MUTED),
        );
        ui.add_space(12.0);

        // --- Add Music Folder: native picker + recursive scan ---
        // Selecting an already-added folder rescans it in place.
        if add_folder_button(ui) {
            if let Some(folder) = rfd::FileDialog::new().pick_folder() {
                self.add_or_rescan_folder(folder);
            }
        }
        ui.add_space(10.0);

        // Index-based loop: rows can remove themselves.
        for i in 0..self.sources.len() {
            let source = self.sources[i].clone();
            let tracks: Vec<Track> = self
                .library
                .tracks
                .iter()
                .filter(|t| t.source_id == source.id)
                .cloned()
                .collect();
            let expanded = self.expanded_sources.contains(&source.id);
            let mut action = SourceRowAction::None;
            let mut toggle_expand = false;
            source_row(ui, &source, expanded, &tracks.len(), &mut action, &mut toggle_expand);
            if toggle_expand {
                if expanded {
                    self.expanded_sources.remove(&source.id);
                } else {
                    self.expanded_sources.insert(source.id);
                }
            }
            // Expanded: indented track list under the row.
            if self.expanded_sources.contains(&source.id) {
                let favorites = self.favorites.clone();
                match source_track_list(
                    ui,
                    &tracks,
                    self.current_track_id,
                    &favorites,
                ) {
                    SourceTrackAction::None => {}
                    SourceTrackAction::Play(id) => self.play_track(id),
                    SourceTrackAction::ToggleFavorite(id) => {
                        if self.favorites.contains(&id) {
                            self.favorites.remove(&id);
                        } else {
                            self.favorites.insert(id);
                        }
                        self.save_state();
                    }
                }
            }
            match action {
                SourceRowAction::None => {}
                SourceRowAction::Rescan => self.rescan_source(source.id),
                SourceRowAction::Remove => self.remove_source(source.id),
            }
            ui.add_space(4.0);
        }
    }
}

/// Outcome of clicking a source row's buttons.
#[derive(Default)]
enum SourceRowAction {
    #[default]
    None,
    Rescan,
    Remove,
}

/// Outcome of clicking inside a source's expanded track list.
enum SourceTrackAction {
    None,
    Play(u32),
    ToggleFavorite(u32),
}

/// Indented list of a source's tracks; clicking a track plays it and the
/// heart toggle on the right likes/unlikes it (persisted like everywhere else).
fn source_track_list(
    ui: &mut Ui,
    tracks: &[Track],
    current_track_id: Option<u32>,
    favorites: &std::collections::HashSet<u32>,
) -> SourceTrackAction {
    if tracks.is_empty() {
        ui.label(
            RichText::new("No tracks in this source yet")
                .small()
                .color(TEXT_FAINT),
        );
        return SourceTrackAction::None;
    }
    let mut action = SourceTrackAction::None;
    for track in tracks {
        let height = 34.0;
        let indent = 70.0;
        let width = ui.available_width() - indent;
        let (rect, response) = ui.allocate_exact_size(Vec2::new(width, height), Sense::click());
        let hovered = response.hovered();
        if hovered {
            ui.painter().add(Shape::rect_filled(
                rect,
                egui::CornerRadius::same(4),
                CARD_HOVER,
            ));
        }
        let is_current = current_track_id == Some(track.id);
        let name_x = rect.left() + 8.0;
        // Disjoint right-side columns: duration pinned to the far edge
        // (~44px), heart 24px wide to its left with a 12px gap, and the
        // artist column truncated short of the heart so nothing overlaps.
        let duration_center_x = rect.right() - 16.0;
        let heart_center_x = rect.right() - 72.0;
        let artist_right_x = rect.right() - 96.0;
        ui.painter().text(
            Pos2::new(name_x, rect.center().y),
            Align2::LEFT_CENTER,
            truncate(
                &track.title,
                (artist_right_x - name_x - 120.0).max(40.0) / 7.0,
            ),
            FontId::proportional(13.5),
            if is_current { ACCENT } else { TEXT },
        );
        ui.painter().text(
            Pos2::new(artist_right_x, rect.center().y),
            Align2::RIGHT_CENTER,
            truncate(&track.artist, 120.0 / 6.0),
            FontId::proportional(12.0),
            TEXT_MUTED,
        );
        // Heart toggle: Spotify green when liked, gray otherwise.
        let is_fav = favorites.contains(&track.id);
        let heart_center = Pos2::new(heart_center_x, rect.center().y);
        let heart_rect = Rect::from_center_size(heart_center, Vec2::splat(24.0));
        let heart_resp = ui
            .interact(heart_rect, Id::new("src-heart").with(track.id), Sense::click())
            .on_hover_text(if is_fav { "Remove from Liked Songs" } else { "Add to Liked Songs" });
        ui.painter().text(
            heart_center,
            Align2::CENTER_CENTER,
            if is_fav { "♥" } else { "♡" },
            FontId::proportional(15.0),
            if is_fav {
                ACCENT
            } else if heart_resp.hovered() || hovered {
                Color32::from_rgb(136, 136, 136) // #888888
            } else {
                TEXT_FAINT
            },
        );
        if heart_resp.clicked() {
            action = SourceTrackAction::ToggleFavorite(track.id);
            continue;
        }
        ui.painter().text(
            Pos2::new(duration_center_x, rect.center().y),
            Align2::RIGHT_CENTER,
            track.duration_label(),
            FontId::proportional(12.0),
            TEXT_FAINT,
        );
        if response.clicked() {
            action = SourceTrackAction::Play(track.id);
        }
    }
    action
}

/// Rounded "+ Add Music Folder" pill button.
fn add_folder_button(ui: &mut Ui) -> bool {
    let label = "＋  Add Music Folder";
    let font = FontId::proportional(14.0);
    let galley = ui.painter().layout(
        label.to_owned(),
        font,
        Color32::BLACK,
        f32::INFINITY,
    );
    let pad = Vec2::new(16.0, 9.0);
    let size = galley.size() + pad * 2.0;
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    let hovered = response.hovered();
    let bg = if response.is_pointer_button_down_on() {
        ACCENT_HOVER_BTN
    } else if hovered {
        ACCENT_HOVER_BTN
    } else {
        ACCENT
    };
    ui.painter()
        .add(Shape::rect_filled(rect, egui::CornerRadius::same((size.y / 2.0) as u8), bg));
    ui.painter()
        .galley(rect.min + pad, galley, Color32::BLACK);
    response.clicked()
}

const ACCENT_HOVER_BTN: Color32 = Color32::from_rgb(30, 215, 96); // #1ED760

// ---------------------------------------------------------------------------
// Cards & rows
// ---------------------------------------------------------------------------

enum RowAction {
    None,
    Play(u32),
    ToggleFavorite(u32),
    Remove(u32),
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
    // Subtle remove button, visible only on row hover.
    if hovered {
        let rm_center = Pos2::new(rect.right() - 104.0, rect.center().y);
        let rm_rect = Rect::from_center_size(rm_center, Vec2::splat(26.0));
        let rm_resp = ui
            .interact(
                rm_rect,
                Id::new("track-remove").with(track.id),
                Sense::click(),
            )
            .on_hover_text("Remove from library");
        ui.painter().text(
            rm_center,
            Align2::CENTER_CENTER,
            "✕",
            FontId::proportional(14.0),
            if rm_resp.hovered() {
                Color32::from_rgb(235, 90, 120)
            } else {
                TEXT_FAINT
            },
        );
        if rm_resp.clicked() {
            return RowAction::Remove(track.id);
        }
    }
    if response.clicked() {
        return RowAction::Play(track.id);
    }
    RowAction::None
}

/// Sidebar library card with a pixel-exact inline delete button. Returns
/// `true` when the row itself is clicked; sets `delete_requested` when the
/// × is clicked.
///
/// Each row is one fixed-size `row_rect` (full sidebar width, 46px tall).
/// All drawing and interaction happens inside it, and the × is positioned
/// at an explicit coordinate anchored to `row_rect.right() - 14.0` — not
/// flowed after text — so every × lands on the same X for every playlist.
fn sidebar_playlist_card(ui: &mut Ui, playlist: &Playlist, delete_requested: &mut bool) -> bool {
    let mut row_clicked = false;
    let height = 46.0;
    let row_rect = Rect::from_min_size(
        ui.cursor().min,
        egui::vec2(ui.available_width(), height),
    );
    ui.scope_builder(
        egui::UiBuilder::new().max_rect(row_rect),
        |ui| {
        ui.set_min_size(egui::vec2(row_rect.width(), height));
        // Row hit area: everything except the × button zone.
        let row_hit_w = row_rect.width() - 28.0;
        let row_hit_rect =
            Rect::from_min_size(row_rect.left_top(), Vec2::new(row_hit_w, height));
        let row_resp = ui
            .interact(
                row_hit_rect,
                Id::new("pl-row").with(&playlist.name),
                Sense::click(),
            )
            .on_hover_text(&playlist.name);
        let row_hovered = row_resp.hovered() || rect_contains_pointer(ui, row_hit_rect);
        if row_hovered {
            ui.painter().add(Shape::rect_filled(
                row_hit_rect,
                egui::CornerRadius::same(6),
                CARD_HOVER,
            ));
        }
        let badge = Rect::from_min_size(
            Pos2::new(row_rect.left() + 8.0, row_rect.center().y - 18.0),
            Vec2::splat(36.0),
        );
        // Playlist badge filled with its persisted accent color; initials on top.
        let color = playlist_color(playlist);
        ui.painter().add(Shape::rect_filled(
            badge,
            egui::CornerRadius::same(6),
            color,
        ));
        ui.painter().text(
            badge.center(),
            Align2::CENTER_CENTER,
            {
                let words: Vec<&str> = playlist.name.split_whitespace().collect();
                let initials: String = words
                    .iter()
                    .filter_map(|w| w.chars().next())
                    .take(2)
                    .collect();
                if initials.is_empty() {
                    "♪".to_owned()
                } else {
                    initials.to_uppercase()
                }
            },
            FontId::proportional(14.0),
            Color32::WHITE,
        );
        ui.painter().text(
            Pos2::new(badge.right() + 10.0, row_rect.center().y - 9.0),
            Align2::LEFT_CENTER,
            truncate(
                &playlist.name,
                (row_hit_rect.right() - badge.right() - 10.0) / 7.0,
            ),
            FontId::proportional(14.0),
            TEXT,
        );
        ui.painter().text(
            Pos2::new(badge.right() + 10.0, row_rect.center().y + 9.0),
            Align2::LEFT_CENTER,
            format!("Playlist • {} tracks", playlist.track_keys.len()),
            FontId::proportional(12.0),
            TEXT_FAINT,
        );
        row_clicked = row_resp.clicked();
        // Pixel-exact × anchored to the right edge of the fixed row_rect.
        let close_rect = egui::Rect::from_center_size(
            egui::pos2(row_rect.right() - 14.0, row_rect.center().y),
            egui::vec2(20.0, 20.0),
        );
        let close_resp = ui
            .interact(
                close_rect,
                Id::new("pl-close").with(&playlist.name),
                Sense::click(),
            )
            .on_hover_text("Delete playlist");
        let color = if close_resp.hovered() {
            Color32::WHITE
        } else {
            Color32::from_rgb(136, 136, 136) // #888888
        };
        paint_x(ui, close_rect.center(), 5.0, color);
        if close_resp.clicked() {
            *delete_requested = true;
            row_clicked = false;
        }
    });
    row_clicked
}

/// Outcome of interacting with a playlist card on the Playlists page.
enum PlaylistCardAction {
    None,
    PlayTrack(Track),
    RemoveTrack(Track),
    DeletePlaylist,
    AddTrack,
    /// Play the whole playlist from its first track.
    PlayPlaylist,
}

/// Playlists page grid card: clickable track rows with hover highlight and
/// per-track remove, a delete-playlist × in the top-right corner, and an
/// "+ Add Track" button at the bottom.
fn playlist_grid_card(
    ui: &mut Ui,
    playlist: &Playlist,
    tracks: &[Track],
    current_track_id: Option<u32>,
    width: f32,
    action: &mut PlaylistCardAction,
) {
    let track_row_h = 30.0;
    let height = 86.0 + tracks.len() as f32 * track_row_h + 40.0;
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    let card_hovered = rect_contains_pointer(ui, rect);
    ui.painter().add(Shape::rect_filled(
        rect,
        egui::CornerRadius::same(8),
        if card_hovered { CARD_HOVER } else { CARD_BG },
    ));
    let badge = Rect::from_min_size(rect.left_top() + Vec2::new(14.0, 14.0), Vec2::splat(64.0));
    album_badge(ui.painter(), badge, &playlist.name);
    // Title/count column stops short of the corner delete button.
    let del_btn_center = Pos2::new(rect.right() - 26.0, rect.top() + 26.0);
    ui.painter().text(
        Pos2::new(badge.right() + 12.0, badge.center().y - 12.0),
        Align2::LEFT_CENTER,
        truncate(&playlist.name, (del_btn_center.x - 18.0 - badge.right() - 12.0) / 8.0),
        FontId::proportional(16.0),
        TEXT,
    );
    ui.painter().text(
        Pos2::new(badge.right() + 12.0, badge.center().y + 12.0),
        Align2::LEFT_CENTER,
        format!("Playlist • {} tracks", playlist.track_keys.len()),
        FontId::proportional(12.5),
        TEXT_MUTED,
    );
    // Delete-playlist button in the top-right corner (separate rect).
    let del_rect = Rect::from_center_size(del_btn_center, Vec2::splat(28.0));
    let del_resp = ui
        .interact(
            del_rect,
            Id::new("pl-card-delete").with(&playlist.name),
            Sense::click(),
        )
        .on_hover_text("Delete playlist");
    let del_color = if del_resp.hovered() {
        Color32::from_rgb(235, 90, 120)
    } else {
        TEXT_MUTED
    };
    paint_x(ui, del_btn_center, 6.0, del_color);
    if del_resp.clicked() {
        *action = PlaylistCardAction::DeletePlaylist;
        return;
    }
    // Track rows: clickable (plays), with a subtle hover remove ×.
    let mut y = badge.bottom() + 12.0;
    let row_x = rect.left() + 14.0;
    let row_w = rect.right() - 14.0 - row_x;
    for track in tracks {
        let track_rect = Rect::from_min_size(Pos2::new(row_x, y), Vec2::new(row_w, track_row_h));
        let row_resp = ui
            .interact(
                Rect::from_min_size(Pos2::new(row_x, y), Vec2::new(row_w - 26.0, track_row_h)),
                Id::new("pl-track-row").with(&playlist.name).with(track.id),
                Sense::click(),
            )
            .on_hover_text(format!("Play {}", track.title));
        if row_resp.hovered() {
            ui.painter().add(Shape::rect_filled(
                track_rect,
                egui::CornerRadius::same(4),
                Color32::from_rgb(44, 44, 44),
            ));
        }
        let is_current = current_track_id == Some(track.id);
        let dur = track.duration_label();
        ui.painter().text(
            Pos2::new(row_x + 6.0, track_rect.center().y),
            Align2::LEFT_CENTER,
            truncate(
                &format!("{} — {}", track.title, track.artist),
                (row_w - 110.0).max(60.0) / 6.3,
            ),
            FontId::proportional(13.0),
            if is_current { ACCENT } else { TEXT_MUTED },
        );
        ui.painter().text(
            Pos2::new(track_rect.right() - 32.0, track_rect.center().y),
            Align2::RIGHT_CENTER,
            &dur,
            FontId::proportional(12.0),
            TEXT_FAINT,
        );
        if row_resp.clicked() {
            *action = PlaylistCardAction::PlayTrack(track.clone());
        }
        // Subtle per-track remove ×, visible on row hover.
        if row_resp.hovered() {
            let rm_center = Pos2::new(track_rect.right() - 14.0, track_rect.center().y);
            let rm_rect = Rect::from_center_size(rm_center, Vec2::splat(22.0));
            let rm_resp = ui
                .interact(
                    rm_rect,
                    Id::new("pl-track-remove").with(&playlist.name).with(track.id),
                    Sense::click(),
                )
                .on_hover_text("Remove from playlist");
            let rm_color = if rm_resp.hovered() {
                Color32::from_rgb(235, 90, 120)
            } else {
                TEXT_FAINT
            };
            paint_x(ui, rm_center, 4.5, rm_color);
            if rm_resp.clicked() {
                *action = PlaylistCardAction::RemoveTrack(track.clone());
                return;
            }
        }
        y += track_row_h;
    }
    // Bottom action row: green "▶ Play" pill (muted when empty) and the
    // "+ Add Track" pill with a painted plus (no glyphs).
    let btn_y = y + 4.0;
    let btn_h = 28.0;

    // --- "▶ Play" pill (left) ---
    let play_label = "  Play";
    let play_font = FontId::proportional(12.5);
    let play_galley = ui
        .painter()
        .layout(play_label.to_owned(), play_font.clone(), Color32::BLACK, f32::INFINITY);
    let tri_size = 10.0;
    let play_pad = Vec2::new(12.0, 5.0);
    let play_size = play_galley.size() + play_pad * 2.0 + Vec2::new(tri_size + 2.0, 0.0);
    let play_rect = Rect::from_min_size(Pos2::new(rect.left() + 14.0, btn_y), play_size);
    let has_tracks = !playlist.track_keys.is_empty();
    let play_resp = if has_tracks {
        let resp = ui
            .interact(
                play_rect,
                Id::new("pl-play").with(&playlist.name),
                Sense::click(),
            )
            .on_hover_text(format!("Play {}", playlist.name));
        let bg = if resp.hovered() { ACCENT_HOVER_BTN } else { ACCENT };
        ui.painter().add(Shape::rect_filled(
            play_rect,
            egui::CornerRadius::same((btn_h / 2.0) as u8),
            bg,
        ));
        // Painted play triangle.
        let tri_center = Pos2::new(
            play_rect.left() + play_pad.x + tri_size / 2.0,
            play_rect.center().y,
        );
        let tw = 4.5;
        ui.painter().add(Shape::convex_polygon(
            vec![
                Pos2::new(tri_center.x - tw * 0.7, tri_center.y - tw),
                Pos2::new(tri_center.x + tw, tri_center.y),
                Pos2::new(tri_center.x - tw * 0.7, tri_center.y + tw),
            ],
            Color32::BLACK,
            Stroke::NONE,
        ));
        ui.painter().galley(
            Pos2::new(tri_center.x + tri_size / 2.0, play_rect.min.y + play_pad.y),
            play_galley,
            Color32::BLACK,
        );
        Some(resp)
    } else {
        // Disabled/muted pill when the playlist is empty.
        ui.painter().add(Shape::rect_filled(
            play_rect,
            egui::CornerRadius::same((btn_h / 2.0) as u8),
            Color32::from_rgb(40, 48, 42),
        ));
        let tri_center = Pos2::new(
            play_rect.left() + play_pad.x + tri_size / 2.0,
            play_rect.center().y,
        );
        let tw = 4.5;
        ui.painter().add(Shape::convex_polygon(
            vec![
                Pos2::new(tri_center.x - tw * 0.7, tri_center.y - tw),
                Pos2::new(tri_center.x + tw, tri_center.y),
                Pos2::new(tri_center.x - tw * 0.7, tri_center.y + tw),
            ],
            Color32::from_rgb(105, 125, 112),
            Stroke::NONE,
        ));
        let muted_galley = ui.painter().layout(
            play_label.to_owned(),
            play_font,
            Color32::from_rgb(105, 125, 112),
            f32::INFINITY,
        );
        ui.painter().galley(
            Pos2::new(tri_center.x + tri_size / 2.0, play_rect.min.y + play_pad.y),
            muted_galley,
            Color32::from_rgb(105, 125, 112),
        );
        None
    };
    if play_resp.is_some_and(|r| r.clicked()) {
        *action = PlaylistCardAction::PlayPlaylist;
    }

    // --- "+ Add Track" pill (right of Play) ---
    let add_label = "  Add Track";
    let add_font = FontId::proportional(12.5);
    let add_galley = ui
        .painter()
        .layout(add_label.to_owned(), add_font, TEXT_MUTED, f32::INFINITY);
    let plus_size = 14.0;
    let add_pad = Vec2::new(10.0, 5.0);
    let add_size = add_galley.size() + add_pad * 2.0 + Vec2::new(plus_size, 0.0);
    let add_rect =
        Rect::from_min_size(Pos2::new(play_rect.right() + 10.0, btn_y), add_size);
    let add_resp = ui
        .interact(
            add_rect,
            Id::new("pl-add-track").with(&playlist.name),
            Sense::click(),
        )
        .on_hover_text("Add a track from your library");
    let add_bg = if add_resp.hovered() {
        Color32::from_rgb(44, 44, 44)
    } else {
        Color32::from_rgb(30, 30, 30)
    };
    ui.painter().add(Shape::rect_filled(
        add_rect,
        egui::CornerRadius::same((add_size.y / 2.0) as u8),
        add_bg,
    ));
    // Painted plus icon before the label.
    let plus_center = Pos2::new(
        add_rect.left() + add_pad.x + plus_size / 2.0,
        add_rect.center().y,
    );
    let plus_color = if add_resp.hovered() { TEXT } else { TEXT_MUTED };
    let arm = 4.0;
    ui.painter().add(Shape::rect_filled(
        Rect::from_center_size(plus_center, Vec2::new(arm * 2.0, 1.8)),
        egui::CornerRadius::same(1),
        plus_color,
    ));
    ui.painter().add(Shape::rect_filled(
        Rect::from_center_size(plus_center, Vec2::new(1.8, arm * 2.0)),
        egui::CornerRadius::same(1),
        plus_color,
    ));
    ui.painter().galley(
        Pos2::new(plus_center.x + plus_size / 2.0, add_rect.min.y + add_pad.y),
        add_galley,
        TEXT_MUTED,
    );
    if add_resp.clicked() {
        *action = PlaylistCardAction::AddTrack;
    }
}

/// Sources page row with expand toggle, rescan (folders only) and remove
/// buttons. Clicking the arrow (or the row) toggles expansion.
#[allow(clippy::too_many_arguments)]
fn source_row(
    ui: &mut Ui,
    source: &Source,
    expanded: bool,
    track_count: &usize,
    action: &mut SourceRowAction,
    toggle_expand: &mut bool,
) {
    let height = 56.0;
    let width = ui.available_width();
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, height), Sense::click());
    let hovered = response.hovered();
    if hovered {
        ui.painter()
            .add(Shape::rect_filled(rect, egui::CornerRadius::same(6), CARD_HOVER));
    }
    let badge = Rect::from_min_size(
        Pos2::new(rect.left() + 36.0, rect.center().y - 24.0),
        Vec2::splat(48.0),
    );
    album_badge(ui.painter(), badge, &source.name);
    // Name/description column stops short of the buttons.
    let text_right = rect.right() - (if source.folder.is_some() { 130.0 } else { 70.0 });
    ui.painter().text(
        Pos2::new(badge.right() + 14.0, rect.center().y - 10.0),
        Align2::LEFT_CENTER,
        truncate(&source.name, (text_right - badge.right() - 14.0) / 7.5),
        FontId::proportional(15.0),
        TEXT,
    );
    ui.painter().text(
        Pos2::new(badge.right() + 14.0, rect.center().y + 10.0),
        Align2::LEFT_CENTER,
        truncate(
            &format!(
                "{} • {} • {} tracks",
                source.kind_label(),
                source.path,
                track_count
            ),
            (text_right - badge.right() - 14.0) / 6.0,
        ),
        FontId::proportional(12.5),
        TEXT_MUTED,
    );
    // Painted expand arrow (▸/▾) on the left; clicking it toggles.
    let arrow_center = Pos2::new(rect.left() + 16.0, rect.center().y);
    let arrow_rect = Rect::from_center_size(arrow_center, Vec2::splat(24.0));
    let arrow_resp =
        ui.interact(arrow_rect, Id::new("src-expand").with(source.id), Sense::click());
    let arrow_color = if arrow_resp.hovered() { TEXT } else { TEXT_MUTED };
    let s = 5.0;
    let triangle = if expanded {
        // ▾ : pointing down
        vec![
            Pos2::new(arrow_center.x - s, arrow_center.y - s * 0.6),
            Pos2::new(arrow_center.x + s, arrow_center.y - s * 0.6),
            Pos2::new(arrow_center.x, arrow_center.y + s * 0.7),
        ]
    } else {
        // ▸ : pointing right
        vec![
            Pos2::new(arrow_center.x - s * 0.6, arrow_center.y - s),
            Pos2::new(arrow_center.x + s * 0.7, arrow_center.y),
            Pos2::new(arrow_center.x - s * 0.6, arrow_center.y + s),
        ]
    };
    ui.painter().add(Shape::convex_polygon(
        triangle,
        arrow_color,
        Stroke::NONE,
    ));
    if arrow_resp.clicked() {
        *toggle_expand = true;
        return;
    }
    // Remove button (every source, including the demo library): painted ×.
    let rm_center = Pos2::new(rect.right() - 30.0, rect.center().y);
    let rm_rect = Rect::from_center_size(rm_center, Vec2::splat(30.0));
    let rm_resp =
        ui.interact(rm_rect, Id::new("src-remove").with(source.id), Sense::click())
            .on_hover_text("Remove source");
    let rm_color = if rm_resp.hovered() {
        Color32::from_rgb(235, 90, 120)
    } else {
        TEXT_MUTED
    };
    paint_x(ui, rm_center, 5.5, rm_color);
    if rm_resp.clicked() {
        *action = SourceRowAction::Remove;
        return;
    }
    // Rescan button (local folders only): painted circular arrow glyph.
    if source.folder.is_some() {
        let rs_center = Pos2::new(rect.right() - 80.0, rect.center().y);
        let rs_rect = Rect::from_center_size(rs_center, Vec2::splat(32.0));
        let rs_resp = ui
            .interact(rs_rect, Id::new("src-rescan").with(source.id), Sense::click())
            .on_hover_text("Rescan folder");
        let rs_color = if rs_resp.hovered() { TEXT } else { TEXT_MUTED };
        // ⟳ : circle with an arrow head at the top right.
        let r = 6.0;
        ui.painter().add(Shape::circle_stroke(
            rs_center,
            r,
            Stroke::new(1.8_f32, rs_color),
        ));
        ui.painter().add(Shape::convex_polygon(
            vec![
                Pos2::new(rs_center.x + r * 0.35, rs_center.y - r - 3.0),
                Pos2::new(rs_center.x + r + 3.0, rs_center.y - r * 0.2),
                Pos2::new(rs_center.x + r * 0.9, rs_center.y - r * 0.15),
            ],
            rs_color,
            Stroke::NONE,
        ));
        if rs_resp.clicked() {
            *action = SourceRowAction::Rescan;
            return;
        }
    }
    // Clicking the row body also toggles expansion.
    if response.clicked() {
        *toggle_expand = true;
    }
}

/// Crisp painted × icon centered at `center`.
fn paint_x(ui: &Ui, center: Pos2, arm: f32, color: Color32) {
    ui.painter().line_segment(
        [
            Pos2::new(center.x - arm, center.y - arm),
            Pos2::new(center.x + arm, center.y + arm),
        ],
        Stroke::new(2.0_f32, color),
    );
    ui.painter().line_segment(
        [
            Pos2::new(center.x - arm, center.y + arm),
            Pos2::new(center.x + arm, center.y - arm),
        ],
        Stroke::new(2.0_f32, color),
    );
}

/// Whether the pointer currently sits inside `rect` (for hand-painted cards
/// whose background rect is not itself interactive).
fn rect_contains_pointer(ui: &Ui, rect: Rect) -> bool {
    ui.input(|i| i.pointer.latest_pos().is_some_and(|p| rect.contains(p)))
}

